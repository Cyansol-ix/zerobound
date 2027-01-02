use zb_proto::{PathProfile, TelemetrySyncPacket};

use crate::contract::PacketPacer;
use crate::imp::rs_fec::{
    FecDecision, FecMode, FecPolicyInput, MAX_FEC_DATA_SHARDS, MAX_FEC_PARITY_SHARDS,
    select_adaptive_fec,
};

/// Default AIMD multiplicative decrease factor on queueing congestion (`0.85x`).
pub const GCC_AIMD_BETA_NUM: u64 = 85;
pub const GCC_AIMD_BETA_DEN: u64 = 100;
/// Stronger decrease factor when BOTH network congestion and decoder overload occur (`0.75x`, §5.5).
pub const GCC_DUAL_BOTTLENECK_BETA_NUM: u64 = 75;
/// Smooth additive/multiplicative recovery gain (`+5%` per `200 ms` probe interval).
pub const GCC_RECOVERY_GAIN_NUM: u64 = 5;
pub const GCC_RECOVERY_GAIN_DEN: u64 = 100;
pub const GCC_RECOVERY_INTERVAL_MS: u64 = 200;
/// Minimum cooldown between consecutive multiplicative decreases (`100 ms`).
pub const GCC_MD_COOLDOWN_MS: u64 = 100;
/// Post-decrease hold period (`400 ms`) before resuming upward probing to prevent sawtooth bounce.
pub const GCC_POST_DECREASE_HOLD_MS: u64 = 400;
/// Sliding window duration (`10_000 ms`) for refreshing `min_owd_us` against slow clock drift.
pub const GCC_MIN_OWD_WINDOW_MS: u64 = 10_000;
/// Clean-link duration (`2_500 ms`) after a congestion cut before releasing the gentle cruise ceiling.
pub const GCC_CEILING_DAMP_MS: u64 = 2_500;
/// Sustained positive OWD gradient threshold per Tech Doc §5.5 (`1200 us` = `1.2 ms`).
pub const GCC_OWD_GRADIENT_OVERUSE_US: i32 = 1_200;
/// Sustained overuse dwell time before cutting bitrate (`150 ms` per Tech Doc §5.5).
pub const GCC_OVERUSE_TIME_THRESHOLD_MS: u64 = 150;
/// High-RTT threshold above which futile 1-RTT NACK is bypassed in favor of LTR (`25 ms`, §5.6.4).
pub const GCC_HIGH_RTT_LTR_THRESHOLD_US: u64 = 25_000;
/// Hysteresis cooldown after stepping down target FPS on decoder overload (`5000 ms`, §5.5).
pub const GCC_DECODE_FPS_HYSTERESIS_MS: u64 = 5_000;
/// Default minimum encoder video bitrate floor (`1.0 Mbps`).
pub const GCC_DEFAULT_MIN_BITRATE_BPS: u64 = 1_000_000;
/// Default maximum encoder video bitrate ceiling (`150.0 Mbps`, providing wire headroom for `4K@144 @ 120 Mbps + FEC`).
pub const GCC_DEFAULT_MAX_BITRATE_BPS: u64 = 150_000_000;
/// Maximum FEC parity ratio permitted while actively congested (`15%`) to avoid self-amplification.
pub const GCC_CONGESTED_MAX_FEC_RATIO: f64 = 0.15;

const TRENDLINE_WINDOW_SIZE: usize = 16;
const TRENDLINE_SMOOTHING_COEFF: f64 = 0.7;
const TRENDLINE_GAIN: f64 = 4.0;
const TRENDLINE_INITIAL_THRESHOLD_MS: f64 = 12.5;
const TRENDLINE_MIN_THRESHOLD_MS: f64 = 6.0;
const TRENDLINE_MAX_THRESHOLD_MS: f64 = 60.0;
const TRENDLINE_K_UP: f64 = 0.0087;
const TRENDLINE_K_DOWN: f64 = 0.039;

/// Three-state GCC-lite delay-gradient bandwidth detector state.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandwidthUsage {
    /// Network queue is actively draining (negative OWD trendline slope).
    Underusing = 0,
    /// Healthy steady-state link (flat OWD trendline; random loss alone stays `Normal`).
    Normal = 1,
    /// Persistent queueing delay buildup (positive OWD trendline sustained >= threshold).
    Overusing = 2,
}

/// Orthogonal 2D root-cause diagnosis per Tech Doc §5.5.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BottleneckKind {
    Healthy = 0,
    NetworkCongestion = 1,
    DecodeOverload = 2,
    DualBottleneck = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AimdState {
    Increase,
    Hold,
    Decrease,
}

/// Telemetry sample fed into [`CongestionController::on_telemetry`] (stack-only, zero alloc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CongestionSample {
    /// Monotonic local timestamp in milliseconds.
    pub now_ms: u64,
    /// Optional absolute/relative one-way delay sample in microseconds.
    pub owd_us: Option<i64>,
    /// Smoothed OWD gradient in microseconds (`> 0` indicates growing network queue).
    pub owd_gradient_us: i32,
    /// Measured pure network RTT in microseconds.
    pub rtt_us: u64,
    /// Receiver-measured effective media throughput in bits per second (`0` if unavailable).
    pub rx_bitrate_bps: u64,
    /// Recent packet loss rate in permille (`0..=1000`, e.g., `50` = `5%`).
    pub loss_rate_permille: u16,
    /// Mean burst loss run length scaled by `100` (e.g., `250` = `2.5` consecutive lost packets).
    pub burst_loss_x100: u16,
    /// Receiver hardware decode P95 latency in microseconds (`0` if unavailable).
    pub decode_p95_us: u32,
    /// Target video frame interval in microseconds (e.g., `16_667` for 60Hz, `6_944` for 144Hz).
    pub frame_interval_us: u32,
    /// Typical data shard count `K` for adaptive FEC sizing.
    pub data_shards: usize,
    /// True when the upcoming frame is an IDR / LTR anchor frame (`w = 1.5`).
    pub is_key_or_ltr_frame: bool,
    /// True when the `600 ms` post-migration protection window is active.
    pub in_migration_protection: bool,
}

impl CongestionSample {
    /// Constructs a [`CongestionSample`] directly from a `0x05` [`TelemetrySyncPacket`].
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub const fn from_telemetry_packet(
        pkt: &TelemetrySyncPacket,
        now_ms: u64,
        owd_us: Option<i64>,
        rtt_us: u64,
        frame_interval_us: u32,
        data_shards: usize,
        is_key_or_ltr_frame: bool,
        in_migration_protection: bool,
    ) -> Self {
        Self {
            now_ms,
            owd_us,
            owd_gradient_us: pkt.owd_gradient_us,
            rtt_us,
            rx_bitrate_bps: (pkt.rx_bitrate_kbps as u64).saturating_mul(1_000),
            loss_rate_permille: pkt.loss_rate_permille,
            burst_loss_x100: pkt.burst_loss_x100,
            decode_p95_us: pkt.decode_p95_us,
            frame_interval_us,
            data_shards,
            is_key_or_ltr_frame,
            in_migration_protection,
        }
    }
}

/// Joint rate, pacing, FEC parity, and LTR recovery control decision emitted by
/// [`CongestionController::on_telemetry`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateDecision {
    /// Target encoder video media bitrate in bits per second.
    pub target_bitrate_bps: u64,
    /// Recommended adaptive FEC parity ratio (`0.0..=0.35`).
    pub fec_parity_ratio: f64,
    /// Recommended wire pacing rate in bits per second for [`PacketPacer::update_bandwidth_bps`].
    pub pacing_rate_bps: u64,
    /// Whether the encoder/recovery loop should use LTR (Long-Term Reference) instead of NACK/IDR.
    pub use_ltr_refresh: bool,
    /// Classified delay-gradient bandwidth usage state.
    pub usage: BandwidthUsage,
    /// 2D orthogonal bottleneck diagnosis (Network vs Decoder).
    pub bottleneck: BottleneckKind,
    /// Detailed hybrid FEC mode and shard count decision.
    pub fec_decision: FecDecision,
    /// Optional FPS cap recommendation when pure/dual decoder overload is detected (`144->90->60`).
    pub recommended_fps_cap: Option<u16>,
}

/// Congestion control contract unifying OWD delay-gradient estimation, AIMD bitrate control,
/// adaptive FEC sizing, and [`PacketPacer`] coupling.
pub trait CongestionController: Send {
    fn on_telemetry(&mut self, sample: &CongestionSample) -> RateDecision;
    fn on_path_migrated(&mut self, now_ms: u64, new_profile: PathProfile, is_wired_lan: bool);
    fn current_usage(&self) -> BandwidthUsage;
    fn current_target_bitrate_bps(&self) -> u64;
    fn last_decision(&self) -> RateDecision;
    fn apply_to_pacer<P: PacketPacer>(&self, pacer: &mut P);
}

#[derive(Debug, Clone, Copy, Default)]
struct TrendPoint {
    time_ms: u64,
    smoothed_delay_ms: f64,
}

/// Configuration parameters for [`GccLiteController`].
#[derive(Debug, Clone, Copy)]
pub struct GccLiteConfig {
    pub initial_bitrate_bps: u64,
    pub min_bitrate_bps: u64,
    pub max_bitrate_bps: u64,
    pub profile: PathProfile,
    pub is_wired_lan: bool,
    pub base_fps_cap: u16,
}

impl Default for GccLiteConfig {
    fn default() -> Self {
        Self {
            initial_bitrate_bps: 30_000_000,
            min_bitrate_bps: GCC_DEFAULT_MIN_BITRATE_BPS,
            max_bitrate_bps: GCC_DEFAULT_MAX_BITRATE_BPS,
            profile: PathProfile::default(),
            is_wired_lan: false,
            base_fps_cap: 144,
        }
    }
}

/// Zero-allocation GCC-lite OWD delay-gradient congestion controller jointly coupled with
/// [`select_adaptive_fec`] (`HybridFecCodec`) and [`PacketPacer`].
#[derive(Debug, Clone)]
pub struct GccLiteController {
    min_bitrate_bps: u64,
    max_bitrate_bps: u64,
    profile: PathProfile,
    is_wired_lan: bool,

    /// Estimated total bottleneck link budget (media + FEC wire rate) in bps.
    estimated_link_bps: u64,
    target_bitrate_bps: u64,
    aimd_state: AimdState,
    usage: BandwidthUsage,

    // Zero-allocation fixed ring buffer for OLS delay trendline filter.
    trend_window: [TrendPoint; TRENDLINE_WINDOW_SIZE],
    trend_count: usize,
    trend_head: usize,
    min_owd_us: Option<i64>,
    min_owd_window_start_ms: u64,
    next_window_min_owd_us: Option<i64>,
    smoothed_delay_ms: f64,
    adaptive_threshold_ms: f64,
    overuse_start_ms: Option<u64>,
    last_sample_ms: Option<u64>,
    last_decrease_ms: Option<u64>,
    congestion_ceiling_bps: Option<u64>,
    steady_cruise: bool,
    last_trendline_slope: f64,

    // 2D Decoder overload FPS hysteresis state (§5.5).
    base_fps_cap: u16,
    active_fps_cap: Option<u16>,
    fps_cooldown_until_ms: u64,

    // Cached last decision for O(1) pacer sync and inspection.
    last_decision: RateDecision,
}

/// Recomputes `ratio`, `parity_shards`, and `mode` consistently whenever congestion capping or
/// migration protection overrides the baseline FEC ratio, ensuring `parity_shards` never exceeds
/// `MAX_FEC_PARITY_SHARDS` and `mode` never contradicts `parity_shards` (e.g., `Disabled` + `M>0`).
fn apply_fec_ratio_override(decision: &mut FecDecision, data_shards: usize, new_ratio: f64) {
    let k = data_shards.clamp(1, MAX_FEC_DATA_SHARDS);
    let safe_ratio = if new_ratio.is_finite() {
        new_ratio.clamp(0.0, 0.35)
    } else {
        0.12
    };
    decision.ratio = safe_ratio;
    let parity = ((k as f64) * safe_ratio)
        .ceil()
        .clamp(1.0, MAX_FEC_PARITY_SHARDS as f64) as usize;
    decision.parity_shards = parity;
    decision.mode = if k == 1 {
        FecMode::Repetition
    } else if parity == 1 {
        FecMode::XorParity
    } else {
        FecMode::ReedSolomon
    };
}

/// Computes OLS linear trendline slope (ms of queueing delay change per second)
/// across the fixed ring buffer with zero heap allocation.
impl GccLiteController {
    pub fn new(config: GccLiteConfig) -> Self {
        let min_bps = config.min_bitrate_bps.max(100_000);
        let max_bps = config.max_bitrate_bps.max(min_bps);
        let init_bps = config.initial_bitrate_bps.clamp(min_bps, max_bps);
        let is_wan = matches!(config.profile, PathProfile::WanP2p { .. });

        let initial_fec = select_adaptive_fec(FecPolicyInput {
            data_shards: 10,
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            is_wan,
            is_wired_lan: config.is_wired_lan,
            is_key_or_ltr_frame: false,
        });
        let initial_decision = RateDecision {
            target_bitrate_bps: init_bps,
            fec_parity_ratio: initial_fec.ratio,
            pacing_rate_bps: init_bps.saturating_mul(120) / 100,
            use_ltr_refresh: is_wan,
            usage: BandwidthUsage::Normal,
            bottleneck: BottleneckKind::Healthy,
            fec_decision: initial_fec,
            recommended_fps_cap: None,
        };

        Self {
            min_bitrate_bps: min_bps,
            max_bitrate_bps: max_bps,
            profile: config.profile,
            is_wired_lan: config.is_wired_lan,
            estimated_link_bps: init_bps,
            target_bitrate_bps: init_bps,
            aimd_state: AimdState::Increase,
            usage: BandwidthUsage::Normal,
            trend_window: [TrendPoint::default(); TRENDLINE_WINDOW_SIZE],
            trend_count: 0,
            trend_head: 0,
            min_owd_us: None,
            min_owd_window_start_ms: 0,
            next_window_min_owd_us: None,
            smoothed_delay_ms: 0.0,
            adaptive_threshold_ms: TRENDLINE_INITIAL_THRESHOLD_MS,
            overuse_start_ms: None,
            last_sample_ms: None,
            last_decrease_ms: None,
            congestion_ceiling_bps: None,
            steady_cruise: false,
            last_trendline_slope: 0.0,
            base_fps_cap: config.base_fps_cap.max(30),
            active_fps_cap: None,
            fps_cooldown_until_ms: 0,
            last_decision: initial_decision,
        }
    }

    #[inline]
    pub const fn estimated_link_bps(&self) -> u64 {
        self.estimated_link_bps
    }

    #[inline]
    pub const fn trendline_slope(&self) -> f64 {
        self.last_trendline_slope
    }

    #[inline]
    pub const fn adaptive_threshold_ms(&self) -> f64 {
        self.adaptive_threshold_ms
    }

    #[inline]
    pub const fn active_profile(&self) -> PathProfile {
        self.profile
    }

    /// Resets the OWD baseline and trendline window (e.g., on Wi-Fi <-> 5G 0-RTT migration)
    /// without discarding the current bitrate estimate abruptly.
    pub fn reset_delay_trendline(&mut self) {
        self.trend_count = 0;
        self.trend_head = 0;
        self.min_owd_us = None;
        self.min_owd_window_start_ms = 0;
        self.next_window_min_owd_us = None;
        self.smoothed_delay_ms = 0.0;
        self.adaptive_threshold_ms = TRENDLINE_INITIAL_THRESHOLD_MS;
        self.overuse_start_ms = None;
        self.congestion_ceiling_bps = None;
        self.steady_cruise = false;
        self.last_trendline_slope = 0.0;
        self.usage = BandwidthUsage::Normal;
    }

    /// Computes OLS linear trendline slope (ms of queueing delay change per second)
    /// across the fixed ring buffer with zero heap allocation.
    fn compute_trendline_slope(&self) -> f64 {
        let n = self.trend_count;
        if n < 3 {
            return 0.0;
        }
        let start = if n == TRENDLINE_WINDOW_SIZE {
            self.trend_head
        } else {
            0
        };
        let base_t = self.trend_window[start].time_ms as f64;

        let mut mean_x = 0.0f64;
        let mut mean_y = 0.0f64;
        for i in 0..n {
            let p = self.trend_window[(start + i) % TRENDLINE_WINDOW_SIZE];
            mean_x += (p.time_ms as f64 - base_t) / 1000.0;
            mean_y += p.smoothed_delay_ms;
        }
        mean_x /= n as f64;
        mean_y /= n as f64;

        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for i in 0..n {
            let p = self.trend_window[(start + i) % TRENDLINE_WINDOW_SIZE];
            let dx = (p.time_ms as f64 - base_t) / 1000.0 - mean_x;
            let dy = p.smoothed_delay_ms - mean_y;
            num += dx * dy;
            den += dx * dx;
        }
        if !den.is_finite() || den <= 1e-9 || !num.is_finite() {
            return 0.0;
        }
        let slope = num / den;
        if slope.is_finite() { slope } else { 0.0 }
    }

    /// Updates the adaptive delay threshold (`gamma_1`) asymmetrically using a bounded
    /// continuous-time exponential smoothing factor (`alpha <= 0.5`) so 50..200 ms steps
    /// never overshoot or oscillate, with strict `NaN`/`Inf` recovery guards.
    fn adapt_threshold(&mut self, modified_trend: f64, dt_ms: u64) {
        if !self.adaptive_threshold_ms.is_finite() {
            self.adaptive_threshold_ms = TRENDLINE_INITIAL_THRESHOLD_MS;
        }
        if !modified_trend.is_finite() {
            return;
        }
        let abs_trend = modified_trend.abs();
        if abs_trend > self.adaptive_threshold_ms + 15.0 {
            return;
        }
        let k = if abs_trend < self.adaptive_threshold_ms {
            TRENDLINE_K_DOWN
        } else {
            TRENDLINE_K_UP
        };
        let dt = (dt_ms.min(200)) as f64;
        // Scale discrete-step rate by 0.25 so at dt=50ms:
        // alpha_down ~= 1 - exp(-0.00975 * 50) ~= 0.386 (<= 0.5, zero overshoot),
        // alpha_up   ~= 1 - exp(-0.002175 * 50) ~= 0.103.
        let alpha = (1.0 - (-(k * 0.25) * dt).exp()).clamp(0.0, 0.5);
        let next = self.adaptive_threshold_ms + alpha * (abs_trend - self.adaptive_threshold_ms);
        self.adaptive_threshold_ms = if next.is_finite() {
            next.clamp(TRENDLINE_MIN_THRESHOLD_MS, TRENDLINE_MAX_THRESHOLD_MS)
        } else {
            TRENDLINE_INITIAL_THRESHOLD_MS
        };
    }

    /// Evaluates delay-gradient overuse detector, returning `(BandwidthUsage, queueing_delay_ms)`.
    fn detect_bandwidth_usage(&mut self, sample: &CongestionSample, dt_ms: u64) -> (BandwidthUsage, f64) {
        if !self.smoothed_delay_ms.is_finite() {
            self.smoothed_delay_ms = 0.0;
        }
        if !self.adaptive_threshold_ms.is_finite() {
            self.adaptive_threshold_ms = TRENDLINE_INITIAL_THRESHOLD_MS;
        }

        // During the 600ms post-migration protection window, re-anchor the base OWD so a route
        // change (e.g. 2ms Wi-Fi -> 28ms 5G) is never misdiagnosed as queueing congestion.
        if sample.in_migration_protection {
            if let Some(owd_us) = sample.owd_us {
                self.min_owd_us = Some(match self.min_owd_us {
                    Some(prev) => prev.min(owd_us),
                    None => owd_us,
                });
            }
            self.overuse_start_ms = None;
            self.usage = BandwidthUsage::Normal;
            return (BandwidthUsage::Normal, 0.0);
        }

        // Derive instantaneous queueing delay in milliseconds with a sliding 10s min-OWD
        // baseline window so multi-hour clock drift never induces permanent false overuse.
        let q_delay_raw = if let Some(owd_us) = sample.owd_us {
            let min_owd = match self.min_owd_us {
                Some(prev) => {
                    let elapsed = sample.now_ms.saturating_sub(self.min_owd_window_start_ms);
                    if elapsed >= GCC_MIN_OWD_WINDOW_MS {
                        let next_base = self
                            .next_window_min_owd_us
                            .map_or(owd_us, |n| n.min(owd_us));
                        self.min_owd_us = Some(next_base);
                        self.min_owd_window_start_ms = sample.now_ms;
                        self.next_window_min_owd_us = None;
                        next_base
                    } else {
                        if elapsed >= GCC_MIN_OWD_WINDOW_MS / 2 {
                            self.next_window_min_owd_us = Some(
                                self.next_window_min_owd_us
                                    .map_or(owd_us, |n| n.min(owd_us)),
                            );
                        }
                        let next = prev.min(owd_us);
                        self.min_owd_us = Some(next);
                        next
                    }
                }
                None => {
                    self.min_owd_us = Some(owd_us);
                    self.min_owd_window_start_ms = sample.now_ms;
                    self.next_window_min_owd_us = None;
                    owd_us
                }
            };
            (owd_us.saturating_sub(min_owd)).max(0) as f64 / 1000.0
        } else {
            // Fall back to integrating the positive/negative reported OWD gradient.
            (self.smoothed_delay_ms + (sample.owd_gradient_us as f64) / 1000.0).max(0.0)
        };
        let q_delay_ms = if q_delay_raw.is_finite() {
            q_delay_raw.max(0.0)
        } else {
            0.0
        };

        let prev_smoothed_delay_ms = self.smoothed_delay_ms;
        let smoothed_next = if self.trend_count == 0 {
            q_delay_ms
        } else {
            TRENDLINE_SMOOTHING_COEFF * self.smoothed_delay_ms
                + (1.0 - TRENDLINE_SMOOTHING_COEFF) * q_delay_ms
        };
        self.smoothed_delay_ms = if smoothed_next.is_finite() {
            smoothed_next.max(0.0)
        } else {
            0.0
        };
        let delay_is_draining = self.trend_count > 0
            && self.smoothed_delay_ms + 0.05 < prev_smoothed_delay_ms
            && sample.owd_gradient_us <= 0;

        self.trend_window[self.trend_head] = TrendPoint {
            time_ms: sample.now_ms,
            smoothed_delay_ms: self.smoothed_delay_ms,
        };
        self.trend_head = (self.trend_head + 1) % TRENDLINE_WINDOW_SIZE;
        if self.trend_count < TRENDLINE_WINDOW_SIZE {
            self.trend_count += 1;
        }

        let slope_raw = self.compute_trendline_slope();
        let slope_ms_per_sec = if slope_raw.is_finite() { slope_raw } else { 0.0 };
        self.last_trendline_slope = slope_ms_per_sec;

        // Convert slope (ms/s) into modified trend units comparable against adaptive threshold.
        let modified_raw =
            (self.trend_count.min(10) as f64) * slope_ms_per_sec * (TRENDLINE_GAIN / 10.0);
        let modified_trend = if modified_raw.is_finite() {
            modified_raw
        } else {
            0.0
        };

        // Distinguish true queueing congestion from random wireless/WAN packet loss and from
        // transient jitter spikes that are already draining:
        // - Random loss has flat/low OWD gradient and flat trendline -> NOT overuse!
        // - Actively draining delay (`smoothed < prev_smoothed && grad <= 0`) -> NOT overuse!
        // - Queueing congestion has rising OWD trendline, sustained gradient > 1.2ms,
        //   or persistent elevated queueing delay (> 12ms) / congestion-correlated loss.
        let gradient_positive = sample.owd_gradient_us > GCC_OWD_GRADIENT_OVERUSE_US;
        let trend_overusing = !delay_is_draining && modified_trend > self.adaptive_threshold_ms;
        let sustained_queue_buildup = !delay_is_draining
            && self.smoothed_delay_ms > 12.0
            && (slope_ms_per_sec >= -0.5 || sample.owd_gradient_us >= 0);
        let congestion_correlated_loss =
            sample.loss_rate_permille >= 100 && (self.smoothed_delay_ms > 3.0 || sample.owd_gradient_us > 600);

        let raw_overusing =
            trend_overusing || gradient_positive || sustained_queue_buildup || congestion_correlated_loss;

        if raw_overusing {
            let start = *self.overuse_start_ms.get_or_insert(sample.now_ms);
            let dwell_ms = sample.now_ms.saturating_sub(start);
            // Trigger overuse once sustained >= 150ms (per §5.5) OR queue is already clearly
            // deep (> 18ms) / high congestion-correlated loss so bottleneck drops converge rapidly.
            if dwell_ms >= GCC_OVERUSE_TIME_THRESHOLD_MS
                || self.smoothed_delay_ms > 18.0
                || congestion_correlated_loss
            {
                self.usage = BandwidthUsage::Overusing;
            }
        } else if modified_trend < -self.adaptive_threshold_ms * 0.6
            || (sample.owd_gradient_us < -GCC_OWD_GRADIENT_OVERUSE_US && self.smoothed_delay_ms > 1.0)
        {
            self.overuse_start_ms = None;
            self.usage = BandwidthUsage::Underusing;
        } else {
            self.overuse_start_ms = None;
            self.usage = BandwidthUsage::Normal;
        }

        self.adapt_threshold(modified_trend, dt_ms);
        (self.usage, self.smoothed_delay_ms)
    }

    fn step_down_fps_cap(&mut self, now_ms: u64) -> Option<u16> {
        if now_ms < self.fps_cooldown_until_ms {
            return self.active_fps_cap;
        }
        let current = self.active_fps_cap.unwrap_or(self.base_fps_cap);
        let next = if current > 144 {
            144
        } else if current > 90 {
            90
        } else if current > 60 {
            60
        } else {
            30
        };
        self.active_fps_cap = Some(next);
        self.fps_cooldown_until_ms = now_ms.saturating_add(GCC_DECODE_FPS_HYSTERESIS_MS);
        self.active_fps_cap
    }
}

impl CongestionController for GccLiteController {
    fn on_telemetry(&mut self, sample: &CongestionSample) -> RateDecision {
        let dt_ms = self
            .last_sample_ms
            .map_or(50, |prev| sample.now_ms.saturating_sub(prev).clamp(1, 2_000));
        self.last_sample_ms = Some(sample.now_ms);

        let (usage, q_delay_ms) = self.detect_bandwidth_usage(sample, dt_ms);

        // 2D Dual-Bottleneck Check (§5.5): `decode_p95_us >= 0.80 * frame_interval_us`.
        let decode_overloaded = sample.frame_interval_us > 0
            && (sample.decode_p95_us as u64).saturating_mul(100)
                >= (sample.frame_interval_us as u64).saturating_mul(80);

        let bottleneck = match (usage == BandwidthUsage::Overusing, decode_overloaded) {
            (false, false) => BottleneckKind::Healthy,
            (true, false) => BottleneckKind::NetworkCongestion,
            (false, true) => BottleneckKind::DecodeOverload,
            (true, true) => BottleneckKind::DualBottleneck,
        };

        let recommended_fps_cap = if decode_overloaded {
            self.step_down_fps_cap(sample.now_ms)
        } else if sample.now_ms >= self.fps_cooldown_until_ms {
            self.active_fps_cap = None;
            None
        } else {
            self.active_fps_cap
        };

        // AIMD State Machine for total wire link budget (`estimated_link_bps`) with
        // anti-oscillation cruise damping and 0fps low-motion collapse protection.
        match usage {
            BandwidthUsage::Overusing => {
                self.aimd_state = AimdState::Decrease;
                self.steady_cruise = false;
                let md_allowed = self
                    .last_decrease_ms
                    .is_none_or(|prev| sample.now_ms.saturating_sub(prev) >= GCC_MD_COOLDOWN_MS);
                if md_allowed {
                    // Remember the pre-cut rate as a temporary congestion ceiling to suppress
                    // periodic 1.5-3s sawtooth overshoot on saturated links.
                    self.congestion_ceiling_bps = Some(self.estimated_link_bps);

                    // Guard against 0fps/low-motion bitrate collapse: only anchor reduction to
                    // `rx_bitrate_bps` when the link is genuinely saturated (`rx >= 25%` of
                    // estimate, elevated loss >= 2%, or deep queue > 15ms).
                    let link_saturated = sample.rx_bitrate_bps >= self.estimated_link_bps / 4
                        || sample.loss_rate_permille >= 20
                        || q_delay_ms > 15.0;
                    let ref_bps = if sample.rx_bitrate_bps > 0 && link_saturated {
                        self.estimated_link_bps.min(sample.rx_bitrate_bps)
                    } else {
                        self.estimated_link_bps
                    };
                    let beta_num = if bottleneck == BottleneckKind::DualBottleneck {
                        GCC_DUAL_BOTTLENECK_BETA_NUM
                    } else {
                        GCC_AIMD_BETA_NUM
                    };
                    let reduced = ref_bps.saturating_mul(beta_num) / GCC_AIMD_BETA_DEN;
                    self.estimated_link_bps = reduced.clamp(self.min_bitrate_bps, self.max_bitrate_bps);
                    self.last_decrease_ms = Some(sample.now_ms);
                }
            }
            BandwidthUsage::Underusing => {
                // Hold bitrate while the network queue is actively draining.
                self.aimd_state = AimdState::Hold;
                self.steady_cruise = false;
            }
            BandwidthUsage::Normal => {
                if self.aimd_state != AimdState::Increase && q_delay_ms <= 3.0 {
                    self.aimd_state = AimdState::Increase;
                }

                // Clear temporary congestion ceiling once the link has remained completely
                // clean and queue-free beyond `GCC_CEILING_DAMP_MS` so genuine capacity
                // recovery (e.g. 8 Mbps -> 35 Mbps) ramps up promptly.
                if let Some(last_dec) = self.last_decrease_ms {
                    if sample.now_ms.saturating_sub(last_dec) >= GCC_CEILING_DAMP_MS
                        && q_delay_ms <= 1.5
                        && sample.loss_rate_permille == 0
                    {
                        self.congestion_ceiling_bps = None;
                    }
                }

                // Hold briefly after a multiplicative decrease before probing upward again.
                let in_post_decrease_hold = self.last_decrease_ms.is_some_and(|prev| {
                    sample.now_ms.saturating_sub(prev) < GCC_POST_DECREASE_HOLD_MS
                });

                // Enter smooth cruise when we already have >= 15% headroom over actual
                // received throughput (prevents periodic runaway probing on clean 120Hz Wi-Fi).
                let has_ample_headroom = sample.rx_bitrate_bps > 0
                    && q_delay_ms <= 2.0
                    && self.estimated_link_bps
                        >= sample.rx_bitrate_bps.saturating_mul(115) / 100;

                // Pure decode overload: hold bitrate steady while FPS steps down (§5.5).
                // Random wireless/WAN loss (>= 2%) with flat OWD: hold bitrate steady (NO 0.85x
                // congestion collapse!) and let adaptive FEC absorb the random/burst loss.
                let hold_for_random_loss = sample.loss_rate_permille >= 20;
                if self.aimd_state == AimdState::Increase
                    && !decode_overloaded
                    && !hold_for_random_loss
                    && !sample.in_migration_protection
                    && !in_post_decrease_hold
                {
                    if has_ample_headroom {
                        self.steady_cruise = true;
                    } else if let Some(ceiling) = self.congestion_ceiling_bps {
                        let cruise_floor = ceiling.saturating_mul(90) / 100;
                        let cruise_cap = ceiling.saturating_mul(96) / 100;
                        if self.estimated_link_bps >= cruise_floor {
                            // Near recent congestion ceiling: damp probing sharply (+1%/s)
                            // to stay flat without sawtooth oscillation.
                            self.steady_cruise = true;
                            let gentle_delta = ((self.estimated_link_bps as u128)
                                .saturating_mul(dt_ms as u128)
                                / 100_000u128) as u64;
                            self.estimated_link_bps = self
                                .estimated_link_bps
                                .saturating_add(gentle_delta)
                                .min(cruise_cap)
                                .clamp(self.min_bitrate_bps, self.max_bitrate_bps);
                        } else {
                            self.steady_cruise = false;
                            let num = (self.estimated_link_bps as u128)
                                .saturating_mul(GCC_RECOVERY_GAIN_NUM as u128)
                                .saturating_mul(dt_ms as u128);
                            let den = (GCC_RECOVERY_GAIN_DEN as u128)
                                .saturating_mul(GCC_RECOVERY_INTERVAL_MS as u128);
                            let delta = (num / den.max(1)).max(50_000) as u64;
                            self.estimated_link_bps = self
                                .estimated_link_bps
                                .saturating_add(delta)
                                .min(cruise_cap)
                                .clamp(self.min_bitrate_bps, self.max_bitrate_bps);
                        }
                    } else {
                        self.steady_cruise = false;
                        // Smooth recovery probe: +5% per 200ms scaled linearly by dt_ms.
                        let num = (self.estimated_link_bps as u128)
                            .saturating_mul(GCC_RECOVERY_GAIN_NUM as u128)
                            .saturating_mul(dt_ms as u128);
                        let den = (GCC_RECOVERY_GAIN_DEN as u128)
                            .saturating_mul(GCC_RECOVERY_INTERVAL_MS as u128);
                        let delta = (num / den.max(1)).max(50_000) as u64;
                        let mut probed = self.estimated_link_bps.saturating_add(delta);

                        // Keep headroom bounded above measured receiver throughput to prevent
                        // sudden burst overshoot when a complex frame arrives.
                        if sample.rx_bitrate_bps > 0 {
                            let rx_cap = sample.rx_bitrate_bps.saturating_mul(120) / 100 + 500_000;
                            probed = probed.min(rx_cap);
                        }
                        self.estimated_link_bps =
                            probed.clamp(self.min_bitrate_bps, self.max_bitrate_bps);
                    }
                } else {
                    self.steady_cruise = in_post_decrease_hold || has_ample_headroom;
                }
            }
        }

        // Joint Adaptive FEC Policy (coupled with `HybridFecCodec::select_adaptive_fec`).
        let is_wan = matches!(self.profile, PathProfile::WanP2p { .. });
        let mut fec_decision = select_adaptive_fec(FecPolicyInput {
            data_shards: sample.data_shards.max(1),
            loss_rate_permille: sample.loss_rate_permille,
            burst_loss_x100: sample.burst_loss_x100,
            is_wan,
            is_wired_lan: self.is_wired_lan,
            is_key_or_ltr_frame: sample.is_key_or_ltr_frame,
        });

        // Under active queueing congestion, cap FEC parity so redundancy never self-amplifies queue.
        if usage == BandwidthUsage::Overusing && fec_decision.ratio > GCC_CONGESTED_MAX_FEC_RATIO {
            apply_fec_ratio_override(
                &mut fec_decision,
                sample.data_shards,
                GCC_CONGESTED_MAX_FEC_RATIO,
            );
        }
        // During post-migration 600ms protection window, keep >= 12% baseline FEC protection.
        if sample.in_migration_protection && fec_decision.ratio < 0.12 {
            apply_fec_ratio_override(&mut fec_decision, sample.data_shards, 0.12);
        }

        let fec_parity_ratio = fec_decision.ratio;

        // Carve encoder video media bitrate out of total link budget so `video + FEC <= link_bps`.
        let target_bitrate_bps = ((self.estimated_link_bps as f64) / (1.0 + fec_parity_ratio))
            .round()
            .clamp(self.min_bitrate_bps as f64, self.max_bitrate_bps as f64) as u64;
        self.target_bitrate_bps = target_bitrate_bps;

        // Pacing rate: drain queue at 1.0x during Overusing; cruise smoothly at 1.08x in steady
        // state (suppressing Wi-Fi 6 micro-bursts) and 1.12x while actively ramping.
        let total_wire_bps = ((target_bitrate_bps as f64) * (1.0 + fec_parity_ratio)).round() as u64;
        let pacing_gain_pct = match usage {
            BandwidthUsage::Overusing => 100u64,
            BandwidthUsage::Underusing => 105u64,
            BandwidthUsage::Normal => {
                if self.steady_cruise {
                    108u64
                } else {
                    112u64
                }
            }
        };
        let pacing_rate_bps = total_wire_bps
            .saturating_mul(pacing_gain_pct)
            .div_ceil(100)
            .max(self.min_bitrate_bps);

        // LTR Refresh Policy (§5.6.4):
        // High RTT (> 25 ms), burst loss (>= 2.0x), >= 3% loss, migration protection, or WanP2p loss.
        let wan_ltr_enabled = matches!(
            self.profile,
            PathProfile::WanP2p {
                enable_ltr_frames: true,
                ..
            }
        );
        let use_ltr_refresh = sample.rtt_us > GCC_HIGH_RTT_LTR_THRESHOLD_US
            || sample.burst_loss_x100 >= 200
            || sample.loss_rate_permille >= 30
            || sample.in_migration_protection
            || (wan_ltr_enabled && sample.loss_rate_permille > 0);

        let decision = RateDecision {
            target_bitrate_bps,
            fec_parity_ratio,
            pacing_rate_bps,
            use_ltr_refresh,
            usage,
            bottleneck,
            fec_decision,
            recommended_fps_cap,
        };
        self.last_decision = decision;
        decision
    }

    fn on_path_migrated(&mut self, _now_ms: u64, new_profile: PathProfile, is_wired_lan: bool) {
        self.profile = new_profile;
        self.is_wired_lan = is_wired_lan;
        self.reset_delay_trendline();
    }

    #[inline]
    fn current_usage(&self) -> BandwidthUsage {
        self.usage
    }

    #[inline]
    fn current_target_bitrate_bps(&self) -> u64 {
        self.target_bitrate_bps
    }

    #[inline]
    fn last_decision(&self) -> RateDecision {
        self.last_decision
    }

    #[inline]
    fn apply_to_pacer<P: PacketPacer>(&self, pacer: &mut P) {
        pacer.update_bandwidth_bps(self.last_decision.pacing_rate_bps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::AdaptiveFecCodec;
    use crate::imp::rs_fec::HybridFecCodec;

    #[test]
    fn adapt_threshold_is_monotonic_without_overshoot_and_recovers_from_non_finite() {
        let mut gcc = GccLiteController::new(GccLiteConfig::default());
        assert!((gcc.adaptive_threshold_ms() - TRENDLINE_INITIAL_THRESHOLD_MS).abs() < 1e-6);

        // Repeated 50 ms steps with mild 8.0 ms trend must converge smoothly downward from 12.5
        // toward 8.0 without ever overshooting below 8.0.
        let mut prev = gcc.adaptive_threshold_ms();
        for _ in 0..20 {
            gcc.adapt_threshold(8.0, 50);
            let cur = gcc.adaptive_threshold_ms();
            assert!(cur.is_finite());
            assert!(
                cur <= prev + 1e-9 && cur >= 8.0 - 1e-9,
                "threshold overshot target 8.0: prev={prev}, cur={cur}"
            );
            prev = cur;
        }

        // Inject NaN and +/-Inf into internal state and inputs: must heal cleanly without NaN propagation.
        gcc.adapt_threshold(f64::NAN, 50);
        assert!(gcc.adaptive_threshold_ms().is_finite());
        gcc.adapt_threshold(f64::INFINITY, 200);
        assert!(gcc.adaptive_threshold_ms().is_finite());

        gcc.adaptive_threshold_ms = f64::NAN;
        gcc.smoothed_delay_ms = f64::INFINITY;
        let sample = CongestionSample {
            now_ms: 100,
            owd_us: Some(5_000),
            owd_gradient_us: 0,
            rtt_us: 10_000,
            rx_bitrate_bps: 20_000_000,
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            decode_p95_us: 1_500,
            frame_interval_us: 16_667,
            data_shards: 10,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        let dec = gcc.on_telemetry(&sample);
        assert!(gcc.adaptive_threshold_ms().is_finite());
        assert!(gcc.trendline_slope().is_finite());
        assert!(dec.fec_parity_ratio.is_finite());
        assert_eq!(dec.usage, BandwidthUsage::Normal);
    }

    #[test]
    fn fec_override_clamps_shards_and_refreshes_mode_consistently() {
        // 1. Wired LAN K=1 with 0% loss initially yields FecMode::Disabled (M=0).
        //    During migration protection (min ratio 12%), mode MUST flip to FecMode::Repetition
        //    with parity_shards == 1 (never Disabled with M > 0!).
        let mut gcc = GccLiteController::new(GccLiteConfig {
            profile: PathProfile::Lan { fec_ratio_pct: 5 },
            is_wired_lan: true,
            ..GccLiteConfig::default()
        });
        let mig_k1 = CongestionSample {
            now_ms: 100,
            owd_us: Some(500),
            owd_gradient_us: 0,
            rtt_us: 1_000,
            rx_bitrate_bps: 30_000_000,
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            decode_p95_us: 1_000,
            frame_interval_us: 6_944,
            data_shards: 1,
            is_key_or_ltr_frame: false,
            in_migration_protection: true,
        };
        let dec1 = gcc.on_telemetry(&mig_k1);
        assert_eq!(dec1.fec_decision.mode, FecMode::Repetition);
        assert_eq!(dec1.fec_decision.parity_shards, 1);

        // 2. Oversized data_shards (> MAX_FEC_DATA_SHARDS) during override MUST clamp parity_shards
        //    to <= MAX_FEC_PARITY_SHARDS and keep HybridFecCodec::encode_parity error-free.
        let mut huge_dec = FecDecision {
            mode: FecMode::Disabled,
            parity_shards: 0,
            ratio: 0.0,
        };
        apply_fec_ratio_override(&mut huge_dec, 10_000, 0.35);
        assert!(huge_dec.parity_shards >= 1 && huge_dec.parity_shards <= MAX_FEC_PARITY_SHARDS);
        assert_eq!(huge_dec.mode, FecMode::ReedSolomon);

        // Verify HybridFecCodec accepts the resulting (clamped K, parity_shards) without PayloadTooLarge.
        let mut codec = HybridFecCodec::new();
        let data_buf = vec![vec![0x5Au8; 64]; MAX_FEC_DATA_SHARDS];
        let data_refs: Vec<&[u8]> = data_buf.iter().map(Vec::as_slice).collect();
        let mut parity_buf = vec![vec![0u8; 64]; huge_dec.parity_shards];
        let mut parity_muts: Vec<&mut [u8]> =
            parity_buf.iter_mut().map(Vec::as_mut_slice).collect();
        codec
            .encode_parity(&data_refs, &mut parity_muts)
            .expect("clamped FEC dimensions must encode cleanly");

        // 3. K=4 with 15% congestion cap => parity=1 => FecMode::XorParity.
        let mut xor_dec = FecDecision {
            mode: FecMode::ReedSolomon,
            parity_shards: 2,
            ratio: 0.30,
        };
        apply_fec_ratio_override(&mut xor_dec, 4, GCC_CONGESTED_MAX_FEC_RATIO);
        assert_eq!(xor_dec.parity_shards, 1);
        assert_eq!(xor_dec.mode, FecMode::XorParity);
    }
}
