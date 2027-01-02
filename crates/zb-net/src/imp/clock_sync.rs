use zb_proto::TelemetrySyncPacket;

pub const TELEMETRY_MSG_PATH_PROBE: u8 = 0;
pub const TELEMETRY_MSG_CLOCK_SYNC_REQ: u8 = 1;
pub const TELEMETRY_MSG_CLOCK_SYNC_RESP: u8 = 2;
pub const TELEMETRY_MSG_CLIENT_TELEMETRY: u8 = 3;

const RTT_WINDOW_SIZE: usize = 10;
const LOWEST_RTT_SAMPLE_COUNT: usize = 3;
const DRIFT_WINDOW_SIZE: usize = 16;
const OWD_HISTORY_SIZE: usize = 10;

#[derive(Debug, Clone, Copy, Default)]
struct ClockSample {
    local_t4_us: u64,
    rtt_us: u64,
    raw_offset_us: i64,
}

#[derive(Debug, Clone, Copy, Default)]
struct DriftPoint {
    local_t_us: u64,
    offset_us: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockSyncUpdate {
    /// Pure network round-trip time: `(T4 - T1) - (T3 - T2)` in microseconds.
    pub rtt_us: u64,
    /// Instantaneous raw clock offset: `((T2 - T1) + (T3 - T4)) / 2` in microseconds.
    pub raw_offset_us: i64,
    /// Filtered static offset (mean of the 3 lowest-RTT samples in the last 10 samples).
    pub estimated_offset_us: f64,
    /// Linear crystal drift slope `gamma` in microseconds per second (ppm).
    pub drift_ppm: f64,
}

/// Zero-allocation PTP-lite (`0x05`) clock synchronization, crystal drift, and OWD gradient tracker.
#[derive(Debug, Clone)]
pub struct ClockSyncTracker {
    samples: [ClockSample; RTT_WINDOW_SIZE],
    sample_count: usize,
    sample_head: usize,

    drift_points: [DriftPoint; DRIFT_WINDOW_SIZE],
    drift_count: usize,
    drift_head: usize,

    owd_history: [i64; OWD_HISTORY_SIZE],
    owd_ts_us: [u64; OWD_HISTORY_SIZE],
    owd_count: usize,
    owd_head: usize,
    min_owd_us: Option<i64>,

    last_rtt_us: u64,
    min_rtt_us: u64,
    estimated_offset_us: f64,
    offset_anchor_local_us: u64,
    drift_ppm: f64,
    last_owd_gradient_us: i32,
}

impl ClockSyncTracker {
    pub const fn new() -> Self {
        Self {
            samples: [ClockSample {
                local_t4_us: 0,
                rtt_us: 0,
                raw_offset_us: 0,
            }; RTT_WINDOW_SIZE],
            sample_count: 0,
            sample_head: 0,

            drift_points: [DriftPoint {
                local_t_us: 0,
                offset_us: 0.0,
            }; DRIFT_WINDOW_SIZE],
            drift_count: 0,
            drift_head: 0,

            owd_history: [0i64; OWD_HISTORY_SIZE],
            owd_ts_us: [0u64; OWD_HISTORY_SIZE],
            owd_count: 0,
            owd_head: 0,
            min_owd_us: None,

            last_rtt_us: 0,
            min_rtt_us: u64::MAX,
            estimated_offset_us: 0.0,
            offset_anchor_local_us: 0,
            drift_ppm: 0.0,
            last_owd_gradient_us: 0,
        }
    }

    /// Builds a `0x05` `ClockSyncReq` packet populated with `t1_send_us`.
    pub fn build_sync_request(probe_seq: u32, t1_send_us: u64) -> TelemetrySyncPacket {
        TelemetrySyncPacket {
            t1_send_us,
            t2_recv_us: 0,
            t3_reply_us: 0,
            probe_seq,
            decode_p50_us: 0,
            decode_p95_us: 0,
            rx_bitrate_kbps: 0,
            last_decoded_frame_id: 0,
            owd_gradient_us: 0,
            loss_rate_permille: 0,
            jitter_buffer_us: 0,
            burst_loss_x100: 0,
            msg_kind: TELEMETRY_MSG_CLOCK_SYNC_REQ,
            render_queue_depth: 0,
        }
    }

    /// Stamps `T2` and `T3` on a received `ClockSyncReq` to produce a `ClockSyncResp`.
    pub fn build_sync_response(
        req: &TelemetrySyncPacket,
        t2_recv_us: u64,
        t3_reply_us: u64,
    ) -> TelemetrySyncPacket {
        let mut resp = *req;
        resp.t2_recv_us = t2_recv_us;
        resp.t3_reply_us = t3_reply_us;
        resp.msg_kind = TELEMETRY_MSG_CLOCK_SYNC_RESP;
        resp
    }

    /// Processes a received `0x05` `TelemetrySyncPacket` (`T1`, `T2`, `T3`) with local receive time `T4`.
    ///
    /// Computes:
    /// - `RTT = (T4 - T1) - (T3 - T2)`
    /// - `raw_offset = ((T2 - T1) + (T3 - T4)) / 2`
    /// - `estimated_offset` = mean of the 3 lowest-RTT samples in the last 10 samples
    /// - `drift_ppm` = linear crystal drift slope `gamma` via OLS regression
    pub fn process_sync_packet(
        &mut self,
        pkt: &TelemetrySyncPacket,
        t4_recv_us: u64,
    ) -> ClockSyncUpdate {
        let t1 = pkt.t1_send_us as i128;
        let t2 = pkt.t2_recv_us as i128;
        let t3 = pkt.t3_reply_us as i128;
        let t4 = t4_recv_us as i128;

        let total_span = t4 - t1;
        let peer_proc = (t3 - t2).max(0);
        let pure_rtt = (total_span - peer_proc).max(0) as u64;

        let raw_offset = (((t2 - t1) + (t3 - t4)) / 2) as i64;

        self.samples[self.sample_head] = ClockSample {
            local_t4_us: t4_recv_us,
            rtt_us: pure_rtt,
            raw_offset_us: raw_offset,
        };
        self.sample_head = (self.sample_head + 1) % RTT_WINDOW_SIZE;
        if self.sample_count < RTT_WINDOW_SIZE {
            self.sample_count += 1;
        }

        self.last_rtt_us = pure_rtt;
        if pure_rtt < self.min_rtt_us {
            self.min_rtt_us = pure_rtt;
        }

        // Select up to 3 lowest-RTT samples from the last 10 samples without heap allocation.
        let mut sorted = [ClockSample::default(); RTT_WINDOW_SIZE];
        let n = self.sample_count;
        sorted[..n].copy_from_slice(&self.samples[..n]);
        sorted[..n].sort_unstable_by_key(|s| s.rtt_us);

        let k = n.min(LOWEST_RTT_SAMPLE_COUNT);
        let sum_offset: f64 = sorted[..k].iter().map(|s| s.raw_offset_us as f64).sum();
        let sum_t4: u128 = sorted[..k].iter().map(|s| s.local_t4_us as u128).sum();
        let mean_offset = sum_offset / (k as f64);

        self.estimated_offset_us = mean_offset;
        self.offset_anchor_local_us = (sum_t4 / (k as u128)) as u64;

        // Record filtered anchor point for linear crystal drift slope regression.
        // Only record samples within 2x of the current best RTT (or during warm-up) so
        // transient queueing spikes do not bias crystal drift estimation.
        let best_rtt = sorted[0].rtt_us;
        if self.drift_count < 3 || pure_rtt <= best_rtt.saturating_mul(2).saturating_add(500) {
            self.drift_points[self.drift_head] = DriftPoint {
                local_t_us: t4_recv_us,
                offset_us: raw_offset as f64,
            };
            self.drift_head = (self.drift_head + 1) % DRIFT_WINDOW_SIZE;
            if self.drift_count < DRIFT_WINDOW_SIZE {
                self.drift_count += 1;
            }
            self.drift_ppm = self.compute_drift_slope_ppm();
        }

        ClockSyncUpdate {
            rtt_us: pure_rtt,
            raw_offset_us: raw_offset,
            estimated_offset_us: self.estimated_offset_us,
            drift_ppm: self.drift_ppm,
        }
    }

    /// Computes linear crystal drift slope `gamma` in microseconds per second (ppm)
    /// using OLS regression over the sliding drift window.
    fn compute_drift_slope_ppm(&self) -> f64 {
        let n = self.drift_count;
        if n < 2 {
            return 0.0;
        }

        // Order points chronologically by ring index so base_t is the oldest sample.
        let start = if n == DRIFT_WINDOW_SIZE {
            self.drift_head
        } else {
            0
        };
        let base_t = self.drift_points[start].local_t_us as f64;

        let mut mean_x = 0.0f64;
        let mut mean_y = 0.0f64;
        for i in 0..n {
            let p = self.drift_points[(start + i) % DRIFT_WINDOW_SIZE];
            let x_sec = (p.local_t_us as f64 - base_t) / 1_000_000.0;
            mean_x += x_sec;
            mean_y += p.offset_us;
        }
        mean_x /= n as f64;
        mean_y /= n as f64;

        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for i in 0..n {
            let p = self.drift_points[(start + i) % DRIFT_WINDOW_SIZE];
            let x_sec = (p.local_t_us as f64 - base_t) / 1_000_000.0;
            let dx = x_sec - mean_x;
            let dy = p.offset_us - mean_y;
            num += dx * dy;
            den += dx * dx;
        }

        if den <= 1e-9 {
            0.0
        } else {
            num / den
        }
    }

    /// Returns drift-compensated clock offset at `local_now_us` (in microseconds).
    #[inline]
    pub fn compensated_offset_us(&self, local_now_us: u64) -> f64 {
        if self.sample_count == 0 {
            return 0.0;
        }
        let dt_sec = (local_now_us as f64 - self.offset_anchor_local_us as f64) / 1_000_000.0;
        self.estimated_offset_us + self.drift_ppm * dt_sec
    }

    /// Records an incoming media frame timestamp (`capture_ts_us` on Host, `rx_local_us` on Client),
    /// returning `(owd_us, owd_gradient_us)`.
    ///
    /// `OWD_raw = (T_rx_local + Delta_offset(T_rx_local)) - capture_ts_us`.
    pub fn record_owd_sample(&mut self, capture_ts_us: u64, rx_local_us: u64) -> (i64, i32) {
        let offset = self.compensated_offset_us(rx_local_us).round() as i64;
        let owd_raw = (rx_local_us as i64)
            .saturating_add(offset)
            .saturating_sub(capture_ts_us as i64);

        self.min_owd_us = Some(match self.min_owd_us {
            Some(prev) => prev.min(owd_raw),
            None => owd_raw,
        });

        let prev_owd = if self.owd_count > 0 {
            let last_idx = (self.owd_head + OWD_HISTORY_SIZE - 1) % OWD_HISTORY_SIZE;
            Some(self.owd_history[last_idx])
        } else {
            None
        };

        self.owd_history[self.owd_head] = owd_raw;
        self.owd_ts_us[self.owd_head] = rx_local_us;
        self.owd_head = (self.owd_head + 1) % OWD_HISTORY_SIZE;
        if self.owd_count < OWD_HISTORY_SIZE {
            self.owd_count += 1;
        }

        // Compute time-normalized OWD gradient over a fixed 100 ms reference window so
        // 60Hz, 120Hz, and 144Hz streams exhibit identical sensitivity to real queue buildup.
        let gradient_i64 = if self.owd_count >= 3 {
            self.compute_owd_window_gradient_us()
        } else if let Some(prev) = prev_owd {
            owd_raw.saturating_sub(prev)
        } else {
            0
        };
        let gradient = gradient_i64.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        self.last_owd_gradient_us = gradient;

        (owd_raw, gradient)
    }

    /// Returns the time-normalized OWD change per 100 ms reference interval (us) across
    /// the sliding window, falling back to step-based OLS only when timestamps are degenerate.
    fn compute_owd_window_gradient_us(&self) -> i64 {
        const REF_WINDOW_US: f64 = 100_000.0;
        let n = self.owd_count;
        if n < 2 {
            return 0;
        }
        let start = if n == OWD_HISTORY_SIZE {
            self.owd_head
        } else {
            0
        };
        let newest_idx = (start + n - 1) % OWD_HISTORY_SIZE;
        let base_t = self.owd_ts_us[start];
        let span_us = self.owd_ts_us[newest_idx].saturating_sub(base_t);

        let mut mean_y = 0.0f64;
        for i in 0..n {
            mean_y += self.owd_history[(start + i) % OWD_HISTORY_SIZE] as f64;
        }
        mean_y /= n as f64;

        if span_us >= 1_000 {
            let mut mean_x = 0.0f64;
            for i in 0..n {
                let idx = (start + i) % OWD_HISTORY_SIZE;
                mean_x += self.owd_ts_us[idx].saturating_sub(base_t) as f64;
            }
            mean_x /= n as f64;

            let mut num = 0.0f64;
            let mut den = 0.0f64;
            for i in 0..n {
                let idx = (start + i) % OWD_HISTORY_SIZE;
                let dx = self.owd_ts_us[idx].saturating_sub(base_t) as f64 - mean_x;
                let dy = self.owd_history[idx] as f64 - mean_y;
                num += dx * dy;
                den += dx * dx;
            }
            if den <= 1e-9 || !num.is_finite() || !den.is_finite() {
                return 0;
            }
            let slope_us_per_us = num / den;
            let normalized = slope_us_per_us * REF_WINDOW_US;
            if normalized.is_finite() {
                return normalized.round() as i64;
            }
            return 0;
        }

        let mean_x = (n - 1) as f64 / 2.0;
        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for i in 0..n {
            let dx = i as f64 - mean_x;
            let dy = self.owd_history[(start + i) % OWD_HISTORY_SIZE] as f64 - mean_y;
            num += dx * dy;
            den += dx * dx;
        }
        if den <= 1e-9 {
            return 0;
        }
        let slope_per_step = num / den;
        (slope_per_step * (n - 1) as f64).round() as i64
    }

    #[inline]
    pub const fn last_rtt_us(&self) -> u64 {
        self.last_rtt_us
    }

    #[inline]
    pub const fn min_rtt_us(&self) -> Option<u64> {
        if self.sample_count == 0 {
            None
        } else {
            Some(self.min_rtt_us)
        }
    }

    #[inline]
    pub const fn estimated_offset_us(&self) -> f64 {
        self.estimated_offset_us
    }

    #[inline]
    pub const fn drift_ppm(&self) -> f64 {
        self.drift_ppm
    }

    #[inline]
    pub const fn owd_gradient_us(&self) -> i32 {
        self.last_owd_gradient_us
    }

    #[inline]
    pub const fn min_owd_us(&self) -> Option<i64> {
        self.min_owd_us
    }

    #[inline]
    pub const fn sample_count(&self) -> usize {
        self.sample_count
    }
}

impl Default for ClockSyncTracker {
    fn default() -> Self {
        Self::new()
    }
}
