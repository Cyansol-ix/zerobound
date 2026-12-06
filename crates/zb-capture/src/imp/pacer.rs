//! High-refresh capture frame pacer (`CaptureFramePacer`) and zero-allocation
//! `T_cap` capture latency telemetry histogram (`CaptureLatencyHistogram`).
//!
//! Designed for ultra-low-latency high-refresh streaming targets (`60 / 120 / 144 / 240 Hz`,
//! including `4K@144Hz` and `1080p@240Hz`) with:
//! - Exact Bresenham nanosecond frame-interval accumulation (zero drift at 144 Hz / 240 Hz).
//! - OS compositor accumulated-frame drop detection (DXGI `AccumulatedFrames > 1` / SCK bursts).
//! - Fixed-size zero-heap `T_cap` latency histogram (P50 / P95 / P99).

/// Maximum supported high-refresh capture target in Hz.
pub const MAX_CAPTURE_REFRESH_HZ: u32 = 240;

/// Default `T_cap` P99 SLA budget for `<= 1080p` streams (`1.0 ms`).
pub const T_CAP_BUDGET_1080P_US: u64 = 1_000;

/// Default `T_cap` P99 SLA budget for `> 1080p` (`4K@144Hz`) streams (`1.6 ms`).
pub const T_CAP_BUDGET_4K_US: u64 = 1_600;

/// Number of fixed latency buckets in [`CaptureLatencyHistogram`].
pub const T_CAP_HISTOGRAM_BUCKETS: usize = 16;

/// Upper bounds (inclusive, in microseconds) for the first 15 buckets;
/// bucket 15 captures overflow (`> 20_000 us`).
pub const T_CAP_BUCKET_UPPER_BOUNDS_US: [u64; T_CAP_HISTOGRAM_BUCKETS - 1] = [
    100, 200, 300, 400, 500, 600, 800, 1_000, 1_200, 1_600, 2_000, 3_000, 5_000, 10_000, 20_000,
];

/// Standard high-refresh capture pacing targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshRateTarget {
    Hz60,
    Hz120,
    Hz144,
    Hz240,
    Custom(u32),
}

impl RefreshRateTarget {
    #[inline]
    pub const fn fps(self) -> u32 {
        match self {
            Self::Hz60 => 60,
            Self::Hz120 => 120,
            Self::Hz144 => 144,
            Self::Hz240 => 240,
            Self::Custom(v) => {
                if v == 0 {
                    60
                } else if v > MAX_CAPTURE_REFRESH_HZ {
                    MAX_CAPTURE_REFRESH_HZ
                } else {
                    v
                }
            }
        }
    }

    /// Exact nominal frame interval in nanoseconds (floor).
    #[inline]
    pub const fn nominal_interval_ns(self) -> u64 {
        1_000_000_000 / (self.fps() as u64)
    }

    /// Exact nominal frame interval in floating-point microseconds.
    #[inline]
    pub fn nominal_interval_us(self) -> f64 {
        1_000_000.0 / f64::from(self.fps())
    }
}

/// Zero-allocation fixed-bucket latency histogram for `T_cap` capture-to-ready telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureLatencyHistogram {
    buckets: [u64; T_CAP_HISTOGRAM_BUCKETS],
    sample_count: u64,
    sum_us: u64,
    min_us: u64,
    max_us: u64,
}

impl Default for CaptureLatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureLatencyHistogram {
    pub const fn new() -> Self {
        Self {
            buckets: [0; T_CAP_HISTOGRAM_BUCKETS],
            sample_count: 0,
            sum_us: 0,
            min_us: u64::MAX,
            max_us: 0,
        }
    }

    pub fn reset(&mut self) {
        self.buckets = [0; T_CAP_HISTOGRAM_BUCKETS];
        self.sample_count = 0;
        self.sum_us = 0;
        self.min_us = u64::MAX;
        self.max_us = 0;
    }

    /// Records a single `T_cap` observation in microseconds with zero heap allocation.
    #[inline]
    pub fn record(&mut self, latency_us: u64) {
        let mut idx = T_CAP_HISTOGRAM_BUCKETS - 1;
        for (i, &upper) in T_CAP_BUCKET_UPPER_BOUNDS_US.iter().enumerate() {
            if latency_us <= upper {
                idx = i;
                break;
            }
        }
        self.buckets[idx] = self.buckets[idx].saturating_add(1);
        self.sample_count = self.sample_count.saturating_add(1);
        self.sum_us = self.sum_us.saturating_add(latency_us);
        if latency_us < self.min_us {
            self.min_us = latency_us;
        }
        if latency_us > self.max_us {
            self.max_us = latency_us;
        }
    }

    #[inline]
    pub const fn count(&self) -> u64 {
        self.sample_count
    }

    #[inline]
    pub const fn buckets(&self) -> &[u64; T_CAP_HISTOGRAM_BUCKETS] {
        &self.buckets
    }

    #[inline]
    pub const fn min_us(&self) -> u64 {
        if self.sample_count == 0 {
            0
        } else {
            self.min_us
        }
    }

    #[inline]
    pub const fn max_us(&self) -> u64 {
        self.max_us
    }

    #[inline]
    pub const fn mean_us(&self) -> u64 {
        match self.sum_us.checked_div(self.sample_count) {
            Some(v) => v,
            None => 0,
        }
    }

    /// Computes conservative upper-bound percentile (e.g. `0.50`, `0.95`, `0.99`) in microseconds.
    pub fn percentile_us(&self, quantile: f64) -> u64 {
        if self.sample_count == 0 {
            return 0;
        }
        let q = quantile.clamp(0.0, 1.0);
        let rank = ((self.sample_count as f64) * q).ceil().max(1.0) as u64;
        let mut cumulative = 0u64;
        for (i, &count) in self.buckets.iter().enumerate() {
            cumulative = cumulative.saturating_add(count);
            if cumulative >= rank {
                return if i < T_CAP_BUCKET_UPPER_BOUNDS_US.len() {
                    T_CAP_BUCKET_UPPER_BOUNDS_US[i].min(self.max_us)
                } else {
                    self.max_us
                };
            }
        }
        self.max_us
    }

    #[inline]
    pub fn p50_us(&self) -> u64 {
        self.percentile_us(0.50)
    }

    #[inline]
    pub fn p95_us(&self) -> u64 {
        self.percentile_us(0.95)
    }

    #[inline]
    pub fn p99_us(&self) -> u64 {
        self.percentile_us(0.99)
    }
}

/// Pacing decision emitted for each captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturePacingDecision {
    /// Whether this frame satisfies the target cadence and should proceed to encode.
    pub should_emit: bool,
    /// Number of stale OS-compositor frames collapsed/dropped before this frame
    /// (`accumulated_os_frames.saturating_sub(1)`).
    pub dropped_accumulated_frames: u32,
    /// Number of target refresh intervals missed since the previous emitted frame.
    pub missed_intervals: u32,
    /// Measured capture latency (`capture_done_us - capture_start_us`) in microseconds.
    pub t_cap_us: u64,
    /// Signed interval error (`actual_interval_us - ideal_interval_us`) in microseconds.
    pub interval_jitter_us: i64,
    /// Ideal monotonic deadline (microseconds) for the next frame.
    pub next_deadline_us: u64,
    /// `true` if `t_cap_us` exceeded the active SLA budget for this resolution.
    pub exceeds_t_cap_budget: bool,
}

/// Aggregate telemetry counters maintained by [`CaptureFramePacer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CapturePacingStats {
    pub total_captured_frames: u64,
    pub total_emitted_frames: u64,
    pub total_oversampled_drops: u64,
    pub total_accumulated_os_drops: u64,
    pub total_missed_intervals: u64,
    pub total_t_cap_budget_overruns: u64,
}

/// Zero-allocation high-refresh capture frame pacer (`60 / 120 / 144 / 240 Hz`).
///
/// Tracks exact sub-millisecond frame intervals using integer nanosecond Bresenham
/// accumulation so non-integer microsecond rates (`144 Hz` = `6944.444... us`,
/// `240 Hz` = `4166.666... us`) exhibit zero cumulative clock drift.
#[derive(Debug, Clone)]
pub struct CaptureFramePacer {
    target: RefreshRateTarget,
    width: u32,
    height: u32,
    t_cap_budget_us: u64,
    interval_ns_floor: u64,
    interval_ns_rem: u64,
    rem_accumulator: u64,
    anchor_next_ns: Option<u64>,
    last_emitted_us: Option<u64>,
    histogram: CaptureLatencyHistogram,
    stats: CapturePacingStats,
}

impl CaptureFramePacer {
    /// Creates a pacer for `(width, height)` at `target` refresh rate.
    pub fn new(width: u32, height: u32, target: RefreshRateTarget) -> Self {
        let fps = u64::from(target.fps());
        let t_cap_budget_us = if width > 1920 || height > 1080 {
            T_CAP_BUDGET_4K_US
        } else {
            T_CAP_BUDGET_1080P_US
        };
        Self {
            target,
            width,
            height,
            t_cap_budget_us,
            interval_ns_floor: 1_000_000_000 / fps,
            interval_ns_rem: 1_000_000_000 % fps,
            rem_accumulator: 0,
            anchor_next_ns: None,
            last_emitted_us: None,
            histogram: CaptureLatencyHistogram::new(),
            stats: CapturePacingStats::default(),
        }
    }

    /// Convenience constructor for `4K@144Hz` (`3840x2160 @ 144 Hz`).
    pub fn for_4k_144hz() -> Self {
        Self::new(3840, 2160, RefreshRateTarget::Hz144)
    }

    /// Convenience constructor for `1080p@240Hz` (`1920x1080 @ 240 Hz`).
    pub fn for_1080p_240hz() -> Self {
        Self::new(1920, 1080, RefreshRateTarget::Hz240)
    }

    /// Reconfigures resolution and refresh rate without heap allocation.
    pub fn reconfigure(&mut self, width: u32, height: u32, target: RefreshRateTarget) {
        let fps = u64::from(target.fps());
        self.target = target;
        self.width = width;
        self.height = height;
        self.t_cap_budget_us = if width > 1920 || height > 1080 {
            T_CAP_BUDGET_4K_US
        } else {
            T_CAP_BUDGET_1080P_US
        };
        self.interval_ns_floor = 1_000_000_000 / fps;
        self.interval_ns_rem = 1_000_000_000 % fps;
        self.rem_accumulator = 0;
        self.anchor_next_ns = None;
        self.last_emitted_us = None;
    }

    #[inline]
    pub const fn target(&self) -> RefreshRateTarget {
        self.target
    }

    #[inline]
    pub const fn target_fps(&self) -> u32 {
        self.target.fps()
    }

    #[inline]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[inline]
    pub const fn t_cap_budget_us(&self) -> u64 {
        self.t_cap_budget_us
    }

    #[inline]
    pub const fn histogram(&self) -> &CaptureLatencyHistogram {
        &self.histogram
    }

    #[inline]
    pub const fn stats(&self) -> CapturePacingStats {
        self.stats
    }

    /// Resets pacing anchor cleanly when resuming from `ZeroFpsState::Idle0Fps`
    /// so the idle silence gap is never miscounted as missed VBlanks.
    pub fn on_resume_from_idle(&mut self, now_us: u64) {
        self.anchor_next_ns = Some(now_us.saturating_mul(1_000));
        self.last_emitted_us = None;
        self.rem_accumulator = 0;
    }

    /// Advances the Bresenham nanosecond deadline by exactly 1 frame period
    /// with zero cumulative drift over `fps` frames (`sum == 1_000_000_000 ns`).
    #[inline]
    pub fn step_exact_interval_ns(&mut self) -> u64 {
        let fps = u64::from(self.target.fps());
        let mut step = self.interval_ns_floor;
        self.rem_accumulator += self.interval_ns_rem;
        if self.rem_accumulator >= fps {
            self.rem_accumulator -= fps;
            step += 1;
        }
        step
    }

    /// Evaluates a newly acquired frame at `(capture_start_us, capture_done_us)` with
    /// OS compositor `accumulated_os_frames` (e.g. DXGI `DXGI_OUTDUPL_FRAME_INFO::AccumulatedFrames`).
    pub fn on_frame_captured(
        &mut self,
        capture_start_us: u64,
        capture_done_us: u64,
        accumulated_os_frames: u32,
    ) -> CapturePacingDecision {
        let t_cap_us = capture_done_us.saturating_sub(capture_start_us);
        self.histogram.record(t_cap_us);
        self.stats.total_captured_frames = self.stats.total_captured_frames.saturating_add(1);

        let exceeds_t_cap_budget = t_cap_us > self.t_cap_budget_us;
        if exceeds_t_cap_budget {
            self.stats.total_t_cap_budget_overruns =
                self.stats.total_t_cap_budget_overruns.saturating_add(1);
        }

        let dropped_accumulated_frames = accumulated_os_frames.saturating_sub(1);
        if dropped_accumulated_frames > 0 {
            self.stats.total_accumulated_os_drops = self
                .stats
                .total_accumulated_os_drops
                .saturating_add(u64::from(dropped_accumulated_frames));
        }

        let now_ns = capture_done_us.saturating_mul(1_000);
        let nominal_ns = self.interval_ns_floor.max(1);

        // First frame (or first frame after idle resume): emit immediately and anchor cadence.
        let Some(prev_emitted_us) = self.last_emitted_us else {
            let step_ns = self.step_exact_interval_ns();
            let next_ns = now_ns.saturating_add(step_ns);
            self.anchor_next_ns = Some(next_ns);
            self.last_emitted_us = Some(capture_done_us);
            self.stats.total_emitted_frames = self.stats.total_emitted_frames.saturating_add(1);
            return CapturePacingDecision {
                should_emit: true,
                dropped_accumulated_frames,
                missed_intervals: 0,
                t_cap_us,
                interval_jitter_us: 0,
                next_deadline_us: next_ns / 1_000,
                exceeds_t_cap_budget,
            };
        };

        let actual_interval_us = capture_done_us.saturating_sub(prev_emitted_us);
        let actual_interval_ns = actual_interval_us.saturating_mul(1_000);
        let ideal_interval_us = (nominal_ns / 1_000) as i64;
        let interval_jitter_us = (actual_interval_us as i64) - ideal_interval_us;

        // If compositor delivered an oversampled burst (< 50% of target frame period and no
        // OS accumulated frames), drop to preserve target pacing without wasting encode budget.
        let min_pacing_ns = nominal_ns / 2;
        if actual_interval_ns < min_pacing_ns && dropped_accumulated_frames == 0 {
            self.stats.total_oversampled_drops =
                self.stats.total_oversampled_drops.saturating_add(1);
            let next_deadline_us = self
                .anchor_next_ns
                .unwrap_or_else(|| now_ns.saturating_add(nominal_ns))
                / 1_000;
            return CapturePacingDecision {
                should_emit: false,
                dropped_accumulated_frames: 0,
                missed_intervals: 0,
                t_cap_us,
                interval_jitter_us,
                next_deadline_us,
                exceeds_t_cap_budget,
            };
        }

        // Detect missed VBlank intervals if gap exceeded 1.75x nominal frame interval.
        let missed_intervals = if actual_interval_ns >= (nominal_ns * 7) / 4 {
            ((actual_interval_ns + (nominal_ns / 2)) / nominal_ns).saturating_sub(1) as u32
        } else {
            0
        };
        if missed_intervals > 0 {
            self.stats.total_missed_intervals = self
                .stats
                .total_missed_intervals
                .saturating_add(u64::from(missed_intervals));
        }

        // Advance exact Bresenham deadline, re-anchoring if we fell > 1 interval behind.
        let step_ns = self.step_exact_interval_ns();
        let next_ns = match self.anchor_next_ns {
            Some(prev_anchor) if now_ns <= prev_anchor.saturating_add(nominal_ns) => {
                prev_anchor.saturating_add(step_ns)
            }
            _ => now_ns.saturating_add(step_ns),
        };
        self.anchor_next_ns = Some(next_ns);
        self.last_emitted_us = Some(capture_done_us);
        self.stats.total_emitted_frames = self.stats.total_emitted_frames.saturating_add(1);

        CapturePacingDecision {
            should_emit: true,
            dropped_accumulated_frames,
            missed_intervals,
            t_cap_us,
            interval_jitter_us,
            next_deadline_us: next_ns / 1_000,
            exceeds_t_cap_budget,
        }
    }
}
