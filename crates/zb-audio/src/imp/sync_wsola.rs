use crate::contract::{
    AudioError, AudioFrameDuration, AudioStreamConfig, OpusStreamCodec, WsolaSyncController,
    AUDIO_SAMPLE_RATE_HZ, AV_DROP_THRESHOLD_MS, AV_RESAMPLE_ADJUST_MAX_RATIO,
    AV_SYNC_TOLERANCE_MS,
};
use crate::imp::codec::LowDelayAudioCodec;
use crate::imp::packetizer::AudioPacketizer;
use zb_proto::PathProfile;

/// Pre-allocated ring buffer capacity in stereo frames (`8192 / 48 kHz ~= 170.67 ms`).
pub const JITTER_RING_CAPACITY_FRAMES: usize = 8192;
const JITTER_RING_MASK: usize = JITTER_RING_CAPACITY_FRAMES - 1;

/// Fixed recent-output history capacity for pitch-synchronous WSOLA expansion (`~5.33 ms`).
const PREV_HIST_FRAMES: usize = 256;

/// Fixed timestamp anchor table size for exact monotonic A/V sync across gaps/drops.
const TS_ANCHOR_CAP: usize = 64;
const TS_ANCHOR_MASK: usize = TS_ANCHOR_CAP - 1;

/// Microseconds per stereo frame at 48 kHz (`1_000_000 / 48_000`).
const US_PER_FRAME: f64 = 1_000_000.0 / AUDIO_SAMPLE_RATE_HZ as f64;
const FRAMES_PER_MS: f32 = AUDIO_SAMPLE_RATE_HZ as f32 / 1000.0;

/// Pitch-synchronous WSOLA splice search bounds (48..=240 frames = 1.0..=5.0 ms, 200..=1000 Hz).
const WSOLA_MIN_SHIFT: usize = 48;
const WSOLA_MAX_SHIFT: usize = 240;
const WSOLA_OLA_LEN: usize = 48;
const WSOLA_TRIGGER_FRAMES: f64 = 48.0;

/// Maximum WSOLA time-scale ratios (matching Section 5.4.3: 0.98x..1.03x).
const WSOLA_MIN_RATE: f32 = 0.98;
const WSOLA_MAX_RATE: f32 = 1.03;

/// LAN jitter buffer bounds (`0..4 ms`, target `2 ms`).
const LAN_JITTER_MIN_MS: f32 = 0.0;
const LAN_JITTER_MAX_MS: f32 = 4.0;
const LAN_JITTER_TARGET_MS: f32 = 2.0;

/// WAN P2P jitter buffer bounds (`2..15 ms`).
const WAN_JITTER_MIN_FLOOR_MS: f32 = 2.0;
const WAN_JITTER_MAX_CEIL_MS: f32 = 15.0;

#[derive(Debug, Clone, Copy, Default)]
struct TsAnchor {
    start_frame: u64,
    capture_ts_us: u64,
}

/// Adaptive jitter buffer and monotonic-clock WSOLA A/V sync controller.
///
/// Key invariants:
/// - Pre-allocated fixed ring buffer: **zero heap allocations** in `push_audio_frame` and
///   `pop_synced_pcm`.
/// - **Video-First No-Wait**: never blocks or slows video presentation.
/// - Dynamic target jitter depth by `PathProfile` (`Lan`: `0..4 ms` target `2 ms`;
///   `WanP2p`: `2..15 ms` adaptive to measured jitter variance).
/// - Smooth pitch-preserving WSOLA time-scale modification (`0.98x..1.03x` / `±0.5%` fine
///   tracking inside `±15 ms`), plus immediate stale-frame drop when audio lags video by
///   `> 60 ms`.
pub struct AudioJitterSync {
    profile: PathProfile,
    min_jitter_ms: f32,
    max_jitter_ms: f32,
    target_jitter_ms: f32,
    jitter_dev_ms: f32,

    // Pre-allocated de-interleaved stereo ring buffer.
    buf_l: [f32; JITTER_RING_CAPACITY_FRAMES],
    buf_r: [f32; JITTER_RING_CAPACITY_FRAMES],
    read_pos: usize,
    write_pos: usize,
    len_frames: usize,

    // Monotonic frame counters & timestamp anchor ring.
    total_pushed_frames: u64,
    total_consumed_frames: u64,
    anchors: [TsAnchor; TS_ANCHOR_CAP],
    anchor_head: usize,
    anchor_tail: usize,
    anchor_len: usize,

    // Last push metadata for jitter estimation.
    last_push_ts_us: u64,
    last_push_frames: usize,
    has_pushed: bool,

    // Recent played output tail for seamless WSOLA expansion & post-drop crossfade.
    prev_l: [f32; PREV_HIST_FRAMES],
    prev_r: [f32; PREV_HIST_FRAMES],
    prev_filled: usize,
    pending_drop_xfade: bool,

    // Fractional time-scale accumulator & telemetry counters.
    time_scale_deficit: f64,
    last_av_drift_ms: f32,
    last_time_scale_ratio: f32,
    dropped_frames_total: u64,
    wsola_compress_events: u64,
    wsola_expand_events: u64,
}

impl AudioJitterSync {
    /// Create a new `AudioJitterSync` configured for `profile`.
    pub fn new(profile: PathProfile) -> Self {
        let mut sync = Self {
            profile,
            min_jitter_ms: LAN_JITTER_MIN_MS,
            max_jitter_ms: LAN_JITTER_MAX_MS,
            target_jitter_ms: LAN_JITTER_TARGET_MS,
            jitter_dev_ms: 0.0,
            buf_l: [0.0; JITTER_RING_CAPACITY_FRAMES],
            buf_r: [0.0; JITTER_RING_CAPACITY_FRAMES],
            read_pos: 0,
            write_pos: 0,
            len_frames: 0,
            total_pushed_frames: 0,
            total_consumed_frames: 0,
            anchors: [TsAnchor::default(); TS_ANCHOR_CAP],
            anchor_head: 0,
            anchor_tail: 0,
            anchor_len: 0,
            last_push_ts_us: 0,
            last_push_frames: 0,
            has_pushed: false,
            prev_l: [0.0; PREV_HIST_FRAMES],
            prev_r: [0.0; PREV_HIST_FRAMES],
            prev_filled: 0,
            pending_drop_xfade: false,
            time_scale_deficit: 0.0,
            last_av_drift_ms: 0.0,
            last_time_scale_ratio: 1.0,
            dropped_frames_total: 0,
            wsola_compress_events: 0,
            wsola_expand_events: 0,
        };
        sync.update_path_profile(profile);
        sync
    }

    /// Clear all buffered audio and reset sync telemetry while keeping the current `PathProfile`.
    pub fn reset(&mut self) {
        self.read_pos = 0;
        self.write_pos = 0;
        self.len_frames = 0;
        self.total_pushed_frames = 0;
        self.total_consumed_frames = 0;
        self.anchor_head = 0;
        self.anchor_tail = 0;
        self.anchor_len = 0;
        self.last_push_ts_us = 0;
        self.last_push_frames = 0;
        self.has_pushed = false;
        self.prev_filled = 0;
        self.pending_drop_xfade = false;
        self.time_scale_deficit = 0.0;
        self.last_av_drift_ms = 0.0;
        self.last_time_scale_ratio = 1.0;
        self.jitter_dev_ms = 0.0;
        self.recompute_target_jitter();
    }

    /// Current active `PathProfile`.
    #[inline]
    pub const fn path_profile(&self) -> PathProfile {
        self.profile
    }

    /// Currently buffered stereo frames.
    #[inline]
    pub const fn buffered_frames(&self) -> usize {
        self.len_frames
    }

    /// Currently buffered audio duration in milliseconds.
    #[inline]
    pub fn buffered_ms(&self) -> f32 {
        self.len_frames as f32 / FRAMES_PER_MS
    }

    /// Current adaptive target jitter buffer depth in milliseconds.
    #[inline]
    pub const fn target_jitter_ms(&self) -> f32 {
        self.target_jitter_ms
    }

    /// Minimum jitter buffer depth bound in milliseconds.
    #[inline]
    pub const fn min_jitter_ms(&self) -> f32 {
        self.min_jitter_ms
    }

    /// Maximum jitter buffer depth bound in milliseconds.
    #[inline]
    pub const fn max_jitter_ms(&self) -> f32 {
        self.max_jitter_ms
    }

    /// Measured EWMA jitter deviation in milliseconds.
    #[inline]
    pub const fn measured_jitter_ms(&self) -> f32 {
        self.jitter_dev_ms
    }

    /// Most recently observed A/V drift (`video_clock_us - audio_head_ts_us`) in milliseconds.
    #[inline]
    pub const fn current_av_drift_ms(&self) -> f32 {
        self.last_av_drift_ms
    }

    /// Most recently applied WSOLA time-scale ratio (`0.98..=1.03`).
    #[inline]
    pub const fn last_time_scale_ratio(&self) -> f32 {
        self.last_time_scale_ratio
    }

    /// Cumulative stereo frames dropped due to overflow or `> 60 ms` A/V fast-drop recovery.
    #[inline]
    pub const fn dropped_frames_total(&self) -> u64 {
        self.dropped_frames_total
    }

    /// Count of WSOLA pitch-synchronous compression splice events.
    #[inline]
    pub const fn wsola_compress_events(&self) -> u64 {
        self.wsola_compress_events
    }

    /// Count of WSOLA pitch-synchronous expansion splice events.
    #[inline]
    pub const fn wsola_expand_events(&self) -> u64 {
        self.wsola_expand_events
    }

    /// Current monotonic capture timestamp (in microseconds) of the head stereo frame.
    pub fn current_head_ts_us(&self) -> Option<f64> {
        if self.anchor_len == 0 || self.len_frames == 0 {
            return None;
        }
        let anchor = self.anchors[self.anchor_head];
        let delta_frames = self
            .total_consumed_frames
            .saturating_sub(anchor.start_frame);
        Some(anchor.capture_ts_us as f64 + delta_frames as f64 * US_PER_FRAME)
    }

    #[inline]
    fn recompute_target_jitter(&mut self) {
        match self.profile {
            PathProfile::Lan { .. } => {
                self.target_jitter_ms = (LAN_JITTER_TARGET_MS + self.jitter_dev_ms)
                    .clamp(self.min_jitter_ms, self.max_jitter_ms);
            }
            PathProfile::WanP2p { .. } => {
                self.target_jitter_ms = (self.min_jitter_ms + 2.0 * self.jitter_dev_ms)
                    .clamp(self.min_jitter_ms, self.max_jitter_ms);
            }
        }
    }

    #[inline]
    fn push_anchor(&mut self, start_frame: u64, capture_ts_us: u64) {
        if self.anchor_len == TS_ANCHOR_CAP {
            self.anchor_head = (self.anchor_head + 1) & TS_ANCHOR_MASK;
            self.anchor_len -= 1;
        }
        self.anchors[self.anchor_tail] = TsAnchor {
            start_frame,
            capture_ts_us,
        };
        self.anchor_tail = (self.anchor_tail + 1) & TS_ANCHOR_MASK;
        self.anchor_len += 1;
    }

    /// Advance the anchor ring head so `anchors[anchor_head]` is the latest anchor with
    /// `start_frame <= self.total_consumed_frames`.
    #[inline]
    fn sync_anchors_to_consumed(&mut self) {
        while self.anchor_len > 1 {
            let next_idx = (self.anchor_head + 1) & TS_ANCHOR_MASK;
            if self.anchors[next_idx].start_frame <= self.total_consumed_frames {
                self.anchor_head = next_idx;
                self.anchor_len -= 1;
            } else {
                break;
            }
        }
    }

    #[inline]
    fn advance_read(&mut self, frames: usize) {
        let count = frames.min(self.len_frames);
        self.read_pos = (self.read_pos + count) & JITTER_RING_MASK;
        self.len_frames -= count;
        self.total_consumed_frames += count as u64;
        self.sync_anchors_to_consumed();
    }

    #[inline]
    fn ring_sample(&self, offset: usize) -> (f32, f32) {
        let idx = (self.read_pos + offset) & JITTER_RING_MASK;
        (self.buf_l[idx], self.buf_r[idx])
    }

    /// Read from virtual continuous stream `S[signed_idx]`, where `signed_idx < 0` reads recent
    /// played history (`prev`) and `signed_idx >= 0` reads `ring[signed_idx]`.
    #[inline]
    fn virtual_sample(&self, signed_idx: isize) -> (f32, f32) {
        if signed_idx < 0 {
            let back = (-signed_idx) as usize;
            let idx = self.prev_filled - back;
            (self.prev_l[idx], self.prev_r[idx])
        } else {
            self.ring_sample(signed_idx as usize)
        }
    }

    #[inline]
    fn virtual_mono(&self, signed_idx: isize) -> f32 {
        let (l, r) = self.virtual_sample(signed_idx);
        0.5 * (l + r)
    }

    /// Append the newly emitted output slice into the fixed `prev_l` / `prev_r` tail history.
    fn record_played_tail(&mut self, out_interleaved: &[f32]) {
        let out_frames = out_interleaved.len() / 2;
        if out_frames == 0 {
            return;
        }
        if out_frames >= PREV_HIST_FRAMES {
            let start = out_frames - PREV_HIST_FRAMES;
            for i in 0..PREV_HIST_FRAMES {
                self.prev_l[i] = out_interleaved[(start + i) * 2];
                self.prev_r[i] = out_interleaved[(start + i) * 2 + 1];
            }
            self.prev_filled = PREV_HIST_FRAMES;
        } else {
            let keep = (PREV_HIST_FRAMES - out_frames).min(self.prev_filled);
            let drop_old = self.prev_filled - keep;
            if keep > 0 && drop_old > 0 {
                self.prev_l.copy_within(drop_old..self.prev_filled, 0);
                self.prev_r.copy_within(drop_old..self.prev_filled, 0);
            }
            for i in 0..out_frames {
                self.prev_l[keep + i] = out_interleaved[i * 2];
                self.prev_r[keep + i] = out_interleaved[i * 2 + 1];
            }
            self.prev_filled = keep + out_frames;
        }
    }

    /// Apply a brief 32-sample smooth crossfade after a fast-drop jump to avoid clicks.
    fn apply_post_drop_xfade(&mut self, out_interleaved: &mut [f32]) {
        if !self.pending_drop_xfade || self.prev_filled == 0 {
            self.pending_drop_xfade = false;
            return;
        }
        let xfade = 32usize.min(out_interleaved.len() / 2);
        let last_l = self.prev_l[self.prev_filled - 1];
        let last_r = self.prev_r[self.prev_filled - 1];
        let denom = xfade as f32;
        for i in 0..xfade {
            let w = 0.5 * (1.0 - (core::f32::consts::PI * (i as f32 + 0.5) / denom).cos());
            out_interleaved[i * 2] = (1.0 - w) * last_l + w * out_interleaved[i * 2];
            out_interleaved[i * 2 + 1] = (1.0 - w) * last_r + w * out_interleaved[i * 2 + 1];
        }
        self.pending_drop_xfade = false;
    }

    /// Find lag `T` in `[min_t ..= max_t]` maximizing normalized cross-correlation between
    /// `S[0..ov]` and `S[sign * T .. sign * T + ov]`.
    fn find_best_wsola_shift(
        &self,
        ov: usize,
        min_t: usize,
        max_t: usize,
        sign: isize,
        fallback_t: usize,
    ) -> usize {
        let mut energy_ref = 0.0f32;
        for i in 0..ov {
            let a = self.virtual_mono(i as isize);
            energy_ref += a * a;
        }
        if energy_ref < 1.0e-10 {
            return fallback_t.clamp(min_t, max_t);
        }

        let mut best_t = fallback_t.clamp(min_t, max_t);
        let mut best_ncc = -2.0f32;

        // Coarse scan (step 2) followed by +/-2 fine refinement.
        let mut t = min_t;
        while t <= max_t {
            let base = sign * (t as isize);
            let mut dot = 0.0f32;
            let mut energy_cand = 0.0f32;
            for i in 0..ov {
                let a = self.virtual_mono(i as isize);
                let b = self.virtual_mono(base + i as isize);
                dot += a * b;
                energy_cand += b * b;
            }
            let denom = (energy_ref * energy_cand).sqrt();
            let ncc = if denom > 1.0e-10 { dot / denom } else { -1.0 };
            if ncc > best_ncc {
                best_ncc = ncc;
                best_t = t;
            }
            t += 2;
        }

        let fine_lo = best_t.saturating_sub(2).max(min_t);
        let fine_hi = (best_t + 2).min(max_t);
        for cand in fine_lo..=fine_hi {
            let base = sign * (cand as isize);
            let mut dot = 0.0f32;
            let mut energy_cand = 0.0f32;
            for i in 0..ov {
                let a = self.virtual_mono(i as isize);
                let b = self.virtual_mono(base + i as isize);
                dot += a * b;
                energy_cand += b * b;
            }
            let denom = (energy_ref * energy_cand).sqrt();
            let ncc = if denom > 1.0e-10 { dot / denom } else { -1.0 };
            if ncc > best_ncc {
                best_ncc = ncc;
                best_t = cand;
            }
        }

        best_t
    }

    /// Perform pitch-synchronous WSOLA compression: emit `out_frames` while consuming
    /// `out_frames + shift` frames from the ring buffer.
    fn pop_wsola_compress(&mut self, out_frames: usize, out_pcm: &mut [f32]) -> usize {
        let max_t = (self.len_frames - out_frames).min(WSOLA_MAX_SHIFT);
        let ov = WSOLA_OLA_LEN.min(out_frames / 2).max(8);
        let fallback = (self.time_scale_deficit.round() as usize).clamp(WSOLA_MIN_SHIFT, max_t);
        let shift = self.find_best_wsola_shift(ov, WSOLA_MIN_SHIFT, max_t, 1, fallback);

        let denom = ov as f32;
        for i in 0..ov {
            let w = 0.5 * (1.0 - (core::f32::consts::PI * (i as f32 + 0.5) / denom).cos());
            let (al, ar) = self.ring_sample(i);
            let (bl, br) = self.ring_sample(i + shift);
            out_pcm[i * 2] = (1.0 - w) * al + w * bl;
            out_pcm[i * 2 + 1] = (1.0 - w) * ar + w * br;
        }
        for i in ov..out_frames {
            let (l, r) = self.ring_sample(i + shift);
            out_pcm[i * 2] = l;
            out_pcm[i * 2 + 1] = r;
        }

        self.advance_read(out_frames + shift);
        self.time_scale_deficit = (self.time_scale_deficit - shift as f64).clamp(-240.0, 240.0);
        self.wsola_compress_events = self.wsola_compress_events.saturating_add(1);
        out_frames * 2
    }

    /// Perform pitch-synchronous WSOLA expansion: emit `out_frames` while consuming only
    /// `out_frames - shift` frames from the ring buffer.
    fn pop_wsola_expand(&mut self, out_frames: usize, out_pcm: &mut [f32]) -> usize {
        let max_t = self.prev_filled.min(WSOLA_MAX_SHIFT).min(out_frames);
        let min_t = WSOLA_MIN_SHIFT.max(out_frames.saturating_sub(self.len_frames));
        let ov = WSOLA_OLA_LEN.min(out_frames / 2).min(self.len_frames);
        if min_t > max_t || ov < 8 {
            return self.pop_passthrough(out_frames, out_pcm);
        }

        let fallback = ((-self.time_scale_deficit).round() as usize).clamp(min_t, max_t);
        let shift = self.find_best_wsola_shift(ov, min_t, max_t, -1, fallback);

        let denom = ov as f32;
        for i in 0..ov {
            let w = 0.5 * (1.0 - (core::f32::consts::PI * (i as f32 + 0.5) / denom).cos());
            let (al, ar) = self.ring_sample(i);
            let (bl, br) = self.virtual_sample(i as isize - shift as isize);
            out_pcm[i * 2] = (1.0 - w) * al + w * bl;
            out_pcm[i * 2 + 1] = (1.0 - w) * ar + w * br;
        }
        for i in ov..out_frames {
            let (l, r) = self.virtual_sample(i as isize - shift as isize);
            out_pcm[i * 2] = l;
            out_pcm[i * 2 + 1] = r;
        }

        self.advance_read(out_frames - shift);
        self.time_scale_deficit = (self.time_scale_deficit + shift as f64).clamp(-240.0, 240.0);
        self.wsola_expand_events = self.wsola_expand_events.saturating_add(1);
        out_frames * 2
    }

    /// Pass-through 1.0x extraction from ring buffer.
    fn pop_passthrough(&mut self, out_frames: usize, out_pcm: &mut [f32]) -> usize {
        let count = out_frames.min(self.len_frames);
        for i in 0..count {
            let (l, r) = self.ring_sample(i);
            out_pcm[i * 2] = l;
            out_pcm[i * 2 + 1] = r;
        }
        self.advance_read(count);
        count * 2
    }

    /// Compute the desired WSOLA time-scale ratio from A/V clock drift and jitter buffer depth.
    fn compute_time_scale_rate(&self, av_lag_ms: Option<f64>) -> f32 {
        let buf_ms = self.buffered_ms();
        let mut rate = 1.0f32;

        if let Some(lag_ms) = av_lag_ms {
            let abs_lag = lag_ms.abs();
            if abs_lag <= 1.0 {
                rate = 1.0;
            } else if abs_lag <= AV_SYNC_TOLERANCE_MS as f64 {
                // Fine clock-drift tracking within +/- 0.5% (`AV_RESAMPLE_ADJUST_MAX_RATIO`).
                let norm = (lag_ms as f32 / AV_SYNC_TOLERANCE_MS).clamp(-1.0, 1.0);
                rate = 1.0 + norm * AV_RESAMPLE_ADJUST_MAX_RATIO;
            } else if lag_ms > AV_SYNC_TOLERANCE_MS as f64 {
                // Smooth catch-up compression (`1.01x..1.03x`) before reaching 60ms drop threshold.
                let span = (AV_DROP_THRESHOLD_MS - AV_SYNC_TOLERANCE_MS).max(1.0);
                let frac = ((lag_ms as f32 - AV_SYNC_TOLERANCE_MS) / span).clamp(0.0, 1.0);
                rate = 1.01 + 0.02 * frac;
            } else {
                // Audio ahead of video by >15ms: smooth pitch-preserving expansion (`0.98x..0.99x`).
                let span = (AV_DROP_THRESHOLD_MS - AV_SYNC_TOLERANCE_MS).max(1.0);
                let frac = ((-lag_ms as f32 - AV_SYNC_TOLERANCE_MS) / span).clamp(0.0, 1.0);
                rate = 0.99 - 0.01 * frac;
            }
        }

        // Section 5.4.3 buffer-depth guardrails:
        // - Over `max_jitter_ms + 4 ms`: compress at `1.01x..1.03x` (unless audio is actively
        //   expanding to wait for a lagging video clock and buffer is still within 60 ms safety).
        // - Below `min_jitter_ms`: gently expand at `0.98x..0.99x` unless severely lagging video.
        let high_water_ms = self.max_jitter_ms + 4.0;
        if buf_ms > high_water_ms
            && (av_lag_ms.is_none_or(|lag| lag >= -1.0) || buf_ms > AV_DROP_THRESHOLD_MS)
        {
            let excess = ((buf_ms - high_water_ms) / 20.0).clamp(0.0, 1.0);
            let buf_rate = 1.01 + 0.02 * excess;
            if buf_rate > rate {
                rate = buf_rate;
            }
        } else if buf_ms < self.min_jitter_ms
            && av_lag_ms.is_none_or(|lag| lag < AV_SYNC_TOLERANCE_MS as f64)
        {
            let deficit = ((self.min_jitter_ms - buf_ms) / self.min_jitter_ms.max(1.0))
                .clamp(0.0, 1.0);
            let buf_rate = 0.99 - 0.01 * deficit;
            if buf_rate < rate {
                rate = buf_rate;
            }
        }

        rate.clamp(WSOLA_MIN_RATE, WSOLA_MAX_RATE)
    }
}

impl Default for AudioJitterSync {
    fn default() -> Self {
        Self::new(PathProfile::default())
    }
}

impl WsolaSyncController for AudioJitterSync {
    fn update_path_profile(&mut self, profile: PathProfile) {
        self.profile = profile;
        match profile {
            PathProfile::Lan { .. } => {
                self.min_jitter_ms = LAN_JITTER_MIN_MS;
                self.max_jitter_ms = LAN_JITTER_MAX_MS;
                self.target_jitter_ms = LAN_JITTER_TARGET_MS;
            }
            PathProfile::WanP2p {
                jitter_buffer_min_ms,
                jitter_buffer_max_ms,
                ..
            } => {
                let min_ms =
                    (jitter_buffer_min_ms as f32).clamp(WAN_JITTER_MIN_FLOOR_MS, WAN_JITTER_MAX_CEIL_MS);
                let max_ms = (jitter_buffer_max_ms as f32).clamp(min_ms, WAN_JITTER_MAX_CEIL_MS);
                self.min_jitter_ms = min_ms;
                self.max_jitter_ms = max_ms;
                self.recompute_target_jitter();
            }
        }
    }

    /// Push interleaved stereo 48 kHz f32 PCM tagged with monotonic `capture_ts_us`.
    /// Performs zero heap allocations.
    fn push_audio_frame(&mut self, capture_ts_us: u64, pcm: &[f32]) -> Result<(), AudioError> {
        if !pcm.len().is_multiple_of(2) {
            return Err(AudioError::BufferError);
        }
        let in_frames = pcm.len() / 2;
        if in_frames == 0 {
            return Ok(());
        }
        if in_frames > JITTER_RING_CAPACITY_FRAMES {
            return Err(AudioError::BufferError);
        }

        // Update EWMA jitter variance estimator from inter-frame timing and buffer excursion.
        if self.has_pushed {
            let expected_us = self.last_push_frames as f64 * US_PER_FRAME;
            let actual_us = capture_ts_us.saturating_sub(self.last_push_ts_us) as f64;
            if actual_us <= expected_us + 40_000.0 {
                let timing_jitter_ms = ((actual_us - expected_us).abs() / 1000.0) as f32;
                let depth_dev_ms = (self.buffered_ms() - self.target_jitter_ms)
                    .abs()
                    .min(WAN_JITTER_MAX_CEIL_MS);
                let obs = timing_jitter_ms.max(depth_dev_ms * 0.25);
                self.jitter_dev_ms = 0.875 * self.jitter_dev_ms + 0.125 * obs;
                self.recompute_target_jitter();
            }
        }
        self.last_push_ts_us = capture_ts_us;
        self.last_push_frames = in_frames;
        self.has_pushed = true;

        // If ring buffer would overflow, drop the oldest frames cleanly.
        if self.len_frames + in_frames > JITTER_RING_CAPACITY_FRAMES {
            let overflow = self.len_frames + in_frames - JITTER_RING_CAPACITY_FRAMES;
            self.advance_read(overflow);
            self.dropped_frames_total = self.dropped_frames_total.saturating_add(overflow as u64);
            self.pending_drop_xfade = true;
        }

        let start_frame = self.total_pushed_frames;
        self.push_anchor(start_frame, capture_ts_us);

        for i in 0..in_frames {
            let idx = (self.write_pos + i) & JITTER_RING_MASK;
            self.buf_l[idx] = pcm[i * 2];
            self.buf_r[idx] = pcm[i * 2 + 1];
        }
        self.write_pos = (self.write_pos + in_frames) & JITTER_RING_MASK;
        self.len_frames += in_frames;
        self.total_pushed_frames += in_frames as u64;

        // Keep anchor head aligned when buffer transitioned from empty -> non-empty.
        self.sync_anchors_to_consumed();
        Ok(())
    }

    /// Pop synchronized interleaved stereo PCM aligned to `video_clock_us` without blocking.
    /// Returns the number of interleaved `f32` samples written to `out_pcm`.
    /// Performs zero heap allocations.
    fn pop_synced_pcm(&mut self, video_clock_us: u64, out_pcm: &mut [f32]) -> usize {
        let out_frames = out_pcm.len() / 2;
        if out_frames == 0 || self.len_frames == 0 {
            return 0;
        }

        // 1. Check monotonic A/V lag; drop stale frames immediately if lag > 60 ms.
        if video_clock_us > 0 {
            if let Some(head_ts_us) = self.current_head_ts_us() {
                let av_lag_ms = (video_clock_us as f64 - head_ts_us) / 1000.0;
                if av_lag_ms > AV_DROP_THRESHOLD_MS as f64 {
                    let target_head_us =
                        (video_clock_us as f64) - (self.target_jitter_ms as f64 * 1000.0);
                    let drop_us = (target_head_us - head_ts_us).max(0.0);
                    let desired_drop = (drop_us / US_PER_FRAME).round() as usize;

                    // Check if the newest buffered sample is itself >60ms stale.
                    let newest_ts_us = head_ts_us + (self.len_frames as f64 * US_PER_FRAME);
                    let newest_lag_ms = (video_clock_us as f64 - newest_ts_us) / 1000.0;

                    let to_drop = if newest_lag_ms > AV_DROP_THRESHOLD_MS as f64 {
                        // Entire buffer is stale (>60ms old): flush all stale audio.
                        self.len_frames
                    } else {
                        // Drop stale prefix while keeping enough frames to output `out_frames`
                        // if those newest frames are fresh.
                        let max_drop = self.len_frames.saturating_sub(out_frames);
                        desired_drop.min(max_drop).max(1)
                    };

                    if to_drop > 0 {
                        self.advance_read(to_drop);
                        self.dropped_frames_total =
                            self.dropped_frames_total.saturating_add(to_drop as u64);
                        self.time_scale_deficit = 0.0;
                        self.pending_drop_xfade = true;
                    }
                    if self.len_frames == 0 {
                        self.last_av_drift_ms = av_lag_ms as f32;
                        self.last_time_scale_ratio = 1.0;
                        return 0;
                    }
                }
            }
        }

        // 2. Measure post-drop A/V drift and choose smooth WSOLA time-scale rate.
        let av_lag_ms = if video_clock_us > 0 {
            self.current_head_ts_us()
                .map(|head_ts_us| (video_clock_us as f64 - head_ts_us) / 1000.0)
        } else {
            None
        };
        if let Some(lag) = av_lag_ms {
            self.last_av_drift_ms = lag as f32;
        }

        let rate = self.compute_time_scale_rate(av_lag_ms);
        self.last_time_scale_ratio = rate;

        // 3. Accumulate fractional time-scale deficit and execute pitch-synchronous WSOLA.
        if (rate - 1.0).abs() > 1.0e-5 {
            self.time_scale_deficit = (self.time_scale_deficit
                + out_frames as f64 * (rate as f64 - 1.0))
                .clamp(-240.0, 240.0);
        } else {
            // Gently decay residual deficit toward 0 when already locked at 1.0x.
            self.time_scale_deficit *= 0.85;
        }

        let written = if rate > 1.0
            && self.time_scale_deficit >= WSOLA_TRIGGER_FRAMES
            && self.len_frames >= out_frames + WSOLA_MIN_SHIFT
            && out_frames >= 16
        {
            self.pop_wsola_compress(out_frames, out_pcm)
        } else if rate < 1.0
            && self.time_scale_deficit <= -WSOLA_TRIGGER_FRAMES
            && self.prev_filled >= WSOLA_MIN_SHIFT
            && out_frames >= WSOLA_MIN_SHIFT
        {
            self.pop_wsola_expand(out_frames, out_pcm)
        } else {
            self.pop_passthrough(out_frames, out_pcm)
        };

        if written > 0 {
            self.apply_post_drop_xfade(&mut out_pcm[..written]);
            self.record_played_tail(&out_pcm[..written]);
        }

        written
    }
}

/// Network path update event driving atomic transitions across [`LowDelayAudioCodec`],
/// [`AudioJitterSync`], and [`AudioPacketizer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkPathEvent {
    pub profile: PathProfile,
    pub packet_loss_permille: u16,
    pub measured_rtt_ms: u16,
}

impl NetworkPathEvent {
    pub const fn lan(packet_loss_permille: u16, measured_rtt_ms: u16) -> Self {
        Self {
            profile: PathProfile::Lan { fec_ratio_pct: 5 },
            packet_loss_permille,
            measured_rtt_ms,
        }
    }

    pub const fn wan_p2p(packet_loss_permille: u16, measured_rtt_ms: u16) -> Self {
        Self {
            profile: PathProfile::WanP2p {
                jitter_buffer_min_ms: 2,
                jitter_buffer_max_ms: 15,
                enable_ltr_frames: true,
                enable_opus_fec: true,
                nat_keepalive_sec: zb_proto::CGNAT_KEEPALIVE_INTERVAL_SEC as u16,
            },
            packet_loss_permille,
            measured_rtt_ms,
        }
    }
}

/// Snapshot of synchronized audio codec, packetizer, and jitter-buffer parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioCoupledState {
    pub profile: PathProfile,
    pub frame_duration: AudioFrameDuration,
    pub inband_fec_active: bool,
    pub effective_loss_permille: u16,
    pub red_count: u8,
    pub jitter_min_ms: f32,
    pub jitter_max_ms: f32,
    pub jitter_target_ms: f32,
}

/// Atomically couples [`LowDelayAudioCodec`] (`5 ms` LAN vs `10 ms` WAN + In-Band FEC),
/// [`AudioJitterSync`] (`0..4 ms` LAN vs `2..15 ms` WAN), and [`AudioPacketizer`] (`red_cnt`)
/// whenever a [`NetworkPathEvent`] switches [`PathProfile`].
pub struct AudioPathCoupler {
    codec: LowDelayAudioCodec,
    jitter_sync: AudioJitterSync,
    packetizer: AudioPacketizer,
    active_profile: PathProfile,
    transitions: u64,
}

impl AudioPathCoupler {
    /// Constructs a new coupler initialized consistently for `initial_profile`.
    pub fn new(initial_profile: PathProfile) -> Result<Self, AudioError> {
        let mut codec = LowDelayAudioCodec::new(AudioStreamConfig::default())?;
        codec.adapt_to_path_profile(initial_profile)?;
        let jitter_sync = AudioJitterSync::new(initial_profile);
        let packetizer = AudioPacketizer::new(codec.recommended_red_count());
        Ok(Self {
            codec,
            jitter_sync,
            packetizer,
            active_profile: initial_profile,
            transitions: 0,
        })
    }

    /// Constructs a coupler wrapping existing audio components and aligns them to `initial_profile`.
    pub fn with_components(
        mut codec: LowDelayAudioCodec,
        mut jitter_sync: AudioJitterSync,
        mut packetizer: AudioPacketizer,
        initial_profile: PathProfile,
    ) -> Result<Self, AudioError> {
        codec.adapt_to_path_profile(initial_profile)?;
        jitter_sync.update_path_profile(initial_profile);
        packetizer.set_red_count(codec.recommended_red_count());
        Ok(Self {
            codec,
            jitter_sync,
            packetizer,
            active_profile: initial_profile,
            transitions: 0,
        })
    }

    /// Atomically applies a [`NetworkPathEvent`] to codec, jitter sync, and packetizer.
    ///
    /// Validates `packet_loss_permille <= 1000` before mutating any state so invalid events
    /// never leave codec and jitter sync out of sync.
    pub fn on_network_path_event(
        &mut self,
        event: NetworkPathEvent,
    ) -> Result<AudioCoupledState, AudioError> {
        if event.packet_loss_permille > 1000 {
            return Err(AudioError::Opus(format!(
                "network path event packet_loss_permille {} exceeds 1000",
                event.packet_loss_permille
            )));
        }

        // Apply atomically: both calls below are infallible once loss permille is validated.
        self.codec.adapt_to_path_profile(event.profile)?;
        self.codec.update_loss_hint(event.packet_loss_permille)?;
        self.jitter_sync.update_path_profile(event.profile);
        self.packetizer
            .set_red_count(self.codec.recommended_red_count());
        self.active_profile = event.profile;
        self.transitions = self.transitions.saturating_add(1);

        Ok(self.state_snapshot())
    }

    /// Convenience helper to switch [`PathProfile`] while retaining the current loss hint.
    pub fn switch_path_profile(
        &mut self,
        profile: PathProfile,
    ) -> Result<AudioCoupledState, AudioError> {
        self.codec.adapt_to_path_profile(profile)?;
        self.jitter_sync.update_path_profile(profile);
        self.packetizer
            .set_red_count(self.codec.recommended_red_count());
        self.active_profile = profile;
        self.transitions = self.transitions.saturating_add(1);
        Ok(self.state_snapshot())
    }

    #[inline]
    pub const fn active_profile(&self) -> PathProfile {
        self.active_profile
    }

    #[inline]
    pub const fn transitions(&self) -> u64 {
        self.transitions
    }

    #[inline]
    pub const fn codec(&self) -> &LowDelayAudioCodec {
        &self.codec
    }

    #[inline]
    pub fn codec_mut(&mut self) -> &mut LowDelayAudioCodec {
        &mut self.codec
    }

    #[inline]
    pub const fn jitter_sync(&self) -> &AudioJitterSync {
        &self.jitter_sync
    }

    #[inline]
    pub fn jitter_sync_mut(&mut self) -> &mut AudioJitterSync {
        &mut self.jitter_sync
    }

    #[inline]
    pub const fn packetizer(&self) -> &AudioPacketizer {
        &self.packetizer
    }

    #[inline]
    pub fn packetizer_mut(&mut self) -> &mut AudioPacketizer {
        &mut self.packetizer
    }

    #[inline]
    pub const fn state_snapshot(&self) -> AudioCoupledState {
        AudioCoupledState {
            profile: self.active_profile,
            frame_duration: self.codec.config().frame_duration,
            inband_fec_active: self.codec.is_inband_fec_active(),
            effective_loss_permille: self.codec.effective_loss_permille(),
            red_count: self.packetizer.red_count(),
            jitter_min_ms: self.jitter_sync.min_jitter_ms(),
            jitter_max_ms: self.jitter_sync.max_jitter_ms(),
            jitter_target_ms: self.jitter_sync.target_jitter_ms(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imp::codec::{
        has_embedded_fec, interleaved_samples, WAN_P2P_FLOOR_LOSS_PERMILLE,
    };
    use crate::imp::packetizer::{
        build_audio_codec_flags, unpack_audio_packet, MAX_SINGLE_CODED_FRAME_BYTES,
    };

    fn make_tone_pcm(duration: AudioFrameDuration, phase_offset: usize) -> Vec<f32> {
        let n_ch = interleaved_samples(duration) / 2;
        let mut pcm = vec![0.0f32; n_ch * 2];
        for i in 0..n_ch {
            let t = (phase_offset + i) as f32 / AUDIO_SAMPLE_RATE_HZ as f32;
            let s = 0.35 * (2.0 * core::f32::consts::PI * 440.0 * t).sin();
            pcm[i * 2] = s;
            pcm[i * 2 + 1] = s * 0.85;
        }
        pcm
    }

    #[test]
    fn lan_zero_loss_skips_lbrr_while_wan_and_nonzero_loss_embed_fec() {
        let mut codec = LowDelayAudioCodec::new(AudioStreamConfig::default()).expect("codec");
        codec
            .adapt_to_path_profile(PathProfile::Lan { fec_ratio_pct: 0 })
            .expect("lan profile");
        codec.update_loss_hint(0).expect("zero loss");
        assert!(!codec.is_inband_fec_active());

        let mut pkt_lan_1 = [0u8; 1024];
        let mut pkt_lan_2 = [0u8; 1024];
        let pcm_5ms_1 = make_tone_pcm(AudioFrameDuration::Ms5, 0);
        let pcm_5ms_2 = make_tone_pcm(AudioFrameDuration::Ms5, 240);

        let n1 = codec.encode_f32(&pcm_5ms_1, &mut pkt_lan_1).expect("enc1");
        let n2 = codec.encode_f32(&pcm_5ms_2, &mut pkt_lan_2).expect("enc2");
        assert!(!has_embedded_fec(&pkt_lan_1[..n1]));
        assert!(
            !has_embedded_fec(&pkt_lan_2[..n2]),
            "LAN with 0 loss permille MUST skip unnecessary LBRR embedding"
        );

        // Enabling non-zero loss on LAN activates LBRR embedding.
        codec.update_loss_hint(20).expect("2% loss");
        assert!(codec.is_inband_fec_active());
        let _ = codec.encode_f32(&pcm_5ms_1, &mut pkt_lan_1).expect("enc3");
        let n4 = codec.encode_f32(&pcm_5ms_2, &mut pkt_lan_2).expect("enc4");
        assert!(has_embedded_fec(&pkt_lan_2[..n4]));
        assert!(n4 > n2, "embedded LBRR increases wire size vs zero-loss LAN");

        // Switching to WanP2p with 0 reported loss forces 10 ms + In-Band FEC + >=50 permille floor.
        codec
            .adapt_to_path_profile(PathProfile::default())
            .expect("wan profile");
        codec.update_loss_hint(0).expect("0 reported on wan");
        assert_eq!(codec.config().frame_duration, AudioFrameDuration::Ms10);
        assert!(codec.is_inband_fec_active());
        assert!(codec.effective_loss_permille() >= WAN_P2P_FLOOR_LOSS_PERMILLE);

        let pcm_10ms_1 = make_tone_pcm(AudioFrameDuration::Ms10, 0);
        let pcm_10ms_2 = make_tone_pcm(AudioFrameDuration::Ms10, 480);
        let mut pkt_wan_1 = [0u8; 1024];
        let mut pkt_wan_2 = [0u8; 1024];
        let _ = codec.encode_f32(&pcm_10ms_1, &mut pkt_wan_1).expect("wan1");
        let nw2 = codec.encode_f32(&pcm_10ms_2, &mut pkt_wan_2).expect("wan2");
        assert!(has_embedded_fec(&pkt_wan_2[..nw2]));
    }

    #[test]
    fn audio_path_coupler_switches_lan_and_wan_atomically() {
        let mut coupler =
            AudioPathCoupler::new(PathProfile::Lan { fec_ratio_pct: 5 }).expect("coupler");
        let init = coupler.state_snapshot();
        assert_eq!(init.frame_duration, AudioFrameDuration::Ms5);
        assert!(!init.inband_fec_active);
        assert_eq!(init.jitter_min_ms, 0.0);
        assert_eq!(init.jitter_max_ms, 4.0);
        assert_eq!(init.red_count, 0);

        // Transition to WanP2p -> 10 ms + FEC + >=50 permille + 2..15 ms jitter + red_cnt >= 1.
        let wan_state = coupler
            .on_network_path_event(NetworkPathEvent::wan_p2p(0, 38))
            .expect("switch to wan");
        assert_eq!(wan_state.frame_duration, AudioFrameDuration::Ms10);
        assert!(wan_state.inband_fec_active);
        assert_eq!(wan_state.effective_loss_permille, WAN_P2P_FLOOR_LOSS_PERMILLE);
        assert_eq!(wan_state.jitter_min_ms, 2.0);
        assert_eq!(wan_state.jitter_max_ms, 15.0);
        assert_eq!(wan_state.red_count, 1);
        assert_eq!(coupler.transitions(), 1);

        // Invalid loss permille (>1000) fails atomically without mutating state.
        let err = coupler
            .on_network_path_event(NetworkPathEvent::lan(1500, 1))
            .unwrap_err();
        assert!(matches!(err, AudioError::Opus(_)));
        assert_eq!(coupler.state_snapshot(), wan_state);
        assert_eq!(coupler.transitions(), 1);

        // Clean transition back to LAN with 0 loss -> 5 ms, no LBRR, 0..4 ms jitter.
        let lan_state = coupler
            .on_network_path_event(NetworkPathEvent::lan(0, 1))
            .expect("switch back to lan");
        assert_eq!(lan_state.frame_duration, AudioFrameDuration::Ms5);
        assert!(!lan_state.inband_fec_active);
        assert_eq!(lan_state.effective_loss_permille, 0);
        assert_eq!(lan_state.jitter_min_ms, 0.0);
        assert_eq!(lan_state.jitter_max_ms, 4.0);
        assert_eq!(lan_state.red_count, 0);
        assert_eq!(coupler.transitions(), 2);
    }

    #[test]
    fn packetizer_clears_history_defensively_on_oversized_synthetic_frame() {
        let mut packetizer = AudioPacketizer::new(2);
        let flags = build_audio_codec_flags(AudioFrameDuration::Ms10, false, true, true);
        let mut wire = [0u8; 1408];

        let f0 = [0x11u8; 64];
        let n0 = packetizer.packetize(10_000, flags, &f0, &mut wire).expect("f0");
        let p0 = unpack_audio_packet(&wire[..n0]).expect("unpack f0");
        assert_eq!(p0.header.frame_seq, 0);
        assert_eq!(p0.redundant_count(), 0);

        // Oversized synthetic frame (> MAX_SINGLE_CODED_FRAME_BYTES = 640B) fits in wire packet
        // but cannot be cached in redundancy history -> MUST clear history defensively.
        let oversized = [0x22u8; MAX_SINGLE_CODED_FRAME_BYTES + 32];
        let n1 = packetizer
            .packetize(20_000, flags, &oversized, &mut wire)
            .expect("oversized f1");
        let p1 = unpack_audio_packet(&wire[..n1]).expect("unpack f1");
        assert_eq!(p1.header.frame_seq, 1);
        assert_eq!(p1.redundant_count(), 1);
        assert_eq!(p1.redundant_frame(0), Some(f0.as_slice()));

        // Next normal frame (seq=2) must NOT mislabel stale f0 as seq-1 (f1)!
        let f2 = [0x33u8; 64];
        let n2 = packetizer.packetize(30_000, flags, &f2, &mut wire).expect("f2");
        let p2 = unpack_audio_packet(&wire[..n2]).expect("unpack f2");
        assert_eq!(p2.header.frame_seq, 2);
        assert_eq!(
            p2.redundant_count(),
            0,
            "history must be cleared defensively after oversized synthetic frame"
        );
    }
}
