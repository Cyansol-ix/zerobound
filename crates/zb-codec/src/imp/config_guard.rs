//! Low-latency encoder configuration guard, GDR wave progression, and
//! last-resort `SoftwareFallbackLimiter`.
//!
//! Enforces ZeroBound encoding iron laws:
//! - `zero_reorder_delay == true` (0 B-frames strictly mandatory — any false config is REJECTED).
//! - Multi-slice framing (default 4 slices/frame at `<= 1080p`, 8 slices/frame at `> 1080p`).
//! - Periodic GDR / Intra-Refresh progression to eliminate large periodic IDR spikes.
//! - Hard cap on `HardwareBackend::SoftwareFallback`: `<= 1920x1080`, `<= 30 fps`, `<= 4` threads.

use crate::contract::{
    CPU_FALLBACK_MAX_FPS, CPU_FALLBACK_MAX_HEIGHT, CPU_FALLBACK_MAX_THREADS,
    CPU_FALLBACK_MAX_WIDTH, EncoderConfig,
};
use zb_capture::MediaError;
use zb_proto::{
    EncodingProfileMode, HardwareBackend, PathProfile, PixelFormat, VideoCodecType,
};

pub const DEFAULT_SLICE_COUNT_1080P: u16 = 4;
pub const DEFAULT_SLICE_COUNT_4K: u16 = 8;
pub const MAX_SLICE_COUNT: u16 = 16;

pub const DEFAULT_GDR_CYCLE_FRAMES_LAN: u16 = 10;
pub const DEFAULT_GDR_CYCLE_FRAMES_WAN: u16 = 8;
pub const MIN_GDR_PERIOD_FRAMES: u16 = 10;

pub const MAX_ENCODER_WIDTH: u32 = 7680;
pub const MAX_ENCODER_HEIGHT: u32 = 4320;
pub const MAX_ENCODER_FPS: u32 = 240;

/// Validated low-latency encoding plan derived from an [`EncoderConfig`].
#[derive(Debug, Clone)]
pub struct ValidatedEncoderPlan {
    pub normalized: EncoderConfig,
    pub gdr_cycle_frames: u16,
    pub vbv_buffer_bits: u32,
    pub max_frame_bytes: Option<u32>,
}

/// Computes recommended slice count (`4` for `<= 1080p`, `8` for `> 1080p`).
pub const fn recommended_slice_count(width: u32, height: u32) -> u16 {
    if width > 1920 || height > 1080 {
        DEFAULT_SLICE_COUNT_4K
    } else {
        DEFAULT_SLICE_COUNT_1080P
    }
}

/// Computes `WanP2p` tight per-frame byte ceiling (`1.8x` mean frame size) to
/// prevent home router / ONT bufferbloat spikes.
pub const fn compute_wan_max_frame_bytes(bitrate_kbps: u32, fps: u32) -> u32 {
    let safe_fps = if fps == 0 { 60 } else { fps };
    // avg_frame_bytes = bitrate_kbps * 1000 / 8 / fps = bitrate_kbps * 125 / fps
    let avg_bytes = ((bitrate_kbps as u64) * 125) / (safe_fps as u64);
    let capped = (avg_bytes * 18) / 10;
    if capped < 1500 {
        1500
    } else if capped > u32::MAX as u64 {
        u32::MAX
    } else {
        capped as u32
    }
}

/// Computes VBV buffer size in bits (`1.5x` frame budget on LAN, `0.75x` on WAN P2P).
pub const fn compute_vbv_buffer_bits(
    bitrate_kbps: u32,
    fps: u32,
    path_profile: PathProfile,
) -> u32 {
    let safe_fps = if fps == 0 { 60 } else { fps };
    let single_frame_bits = ((bitrate_kbps as u64) * 1000) / (safe_fps as u64);
    let vbv = match path_profile {
        PathProfile::Lan { .. } => (single_frame_bits * 3) / 2,
        PathProfile::WanP2p { .. } => (single_frame_bits * 3) / 4,
    };
    if vbv < 8_000 {
        8_000
    } else if vbv > u32::MAX as u64 {
        u32::MAX
    } else {
        vbv as u32
    }
}

/// Constructs a compliant default low-latency [`EncoderConfig`] (0 B-frames,
/// 4/8 slices, GDR Intra-Refresh enabled).
pub fn default_low_latency_config(
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodecType,
    path_profile: PathProfile,
) -> EncoderConfig {
    let enable_ltr = matches!(
        path_profile,
        PathProfile::WanP2p {
            enable_ltr_frames: true,
            ..
        }
    );
    let bitrate_kbps = match path_profile {
        PathProfile::Lan { .. } => {
            if width > 1920 || height > 1080 {
                60_000
            } else {
                25_000
            }
        }
        PathProfile::WanP2p { .. } => {
            if width > 1920 || height > 1080 {
                25_000
            } else {
                12_000
            }
        }
    };
    let max_bitrate_kbps = (bitrate_kbps * 13) / 10;
    let gdr_period = fps.saturating_mul(2).clamp(MIN_GDR_PERIOD_FRAMES as u32, u16::MAX as u32) as u16;

    EncoderConfig {
        width,
        height,
        fps,
        codec,
        pixel_format: PixelFormat::Nv12,
        path_profile,
        profile_mode: EncodingProfileMode::LowLatencyGaming,
        bitrate_kbps,
        max_bitrate_kbps,
        slice_count: recommended_slice_count(width, height),
        intra_refresh_period_frames: gdr_period,
        intra_refresh: true,
        zero_reorder_delay: true,
        enable_ltr,
        enable_10bit: false,
    }
}

/// Strictly validates an [`EncoderConfig`] against ZeroBound's ultra-low-latency rules.
///
/// Rejects:
/// - `zero_reorder_delay == false` (0 B-frames iron law)
/// - Invalid dimensions, odd dimensions on 4:2:0 formats, invalid FPS, or invalid bitrates
/// - `slice_count > MAX_SLICE_COUNT`
/// - Too-short `intra_refresh_period_frames` (`1..MIN_GDR_PERIOD_FRAMES`)
///
/// Normalizes:
/// - `slice_count == 0` -> default 4 slices/frame (`<= 1080p`) or 8 slices/frame (`> 1080p`)
/// - `intra_refresh && intra_refresh_period_frames == 0` -> `2 * fps`
pub fn validate_low_latency_config(config: &EncoderConfig) -> Result<ValidatedEncoderPlan, MediaError> {
    if !config.zero_reorder_delay {
        return Err(MediaError::EncoderInitFailed(
            "zero_reorder_delay must be true (B-frames are strictly forbidden)".into(),
        ));
    }

    if config.width == 0
        || config.height == 0
        || config.width > MAX_ENCODER_WIDTH
        || config.height > MAX_ENCODER_HEIGHT
    {
        return Err(MediaError::EncoderInitFailed(format!(
            "invalid encoder dimensions: {}x{}",
            config.width, config.height
        )));
    }

    let requires_even_dims = matches!(config.pixel_format, PixelFormat::Nv12 | PixelFormat::P010);
    if requires_even_dims && (!config.width.is_multiple_of(2) || !config.height.is_multiple_of(2)) {
        return Err(MediaError::EncoderInitFailed(format!(
            "4:2:0 pixel format {:?} requires even dimensions, got {}x{}",
            config.pixel_format, config.width, config.height
        )));
    }

    if config.fps == 0 || config.fps > MAX_ENCODER_FPS {
        return Err(MediaError::EncoderInitFailed(format!(
            "invalid encoder fps: {} (expected 1..={MAX_ENCODER_FPS})",
            config.fps
        )));
    }

    if config.bitrate_kbps == 0 || config.max_bitrate_kbps < config.bitrate_kbps {
        return Err(MediaError::EncoderInitFailed(format!(
            "invalid bitrate bounds: target={} kbps, max={} kbps",
            config.bitrate_kbps, config.max_bitrate_kbps
        )));
    }

    if config.slice_count > MAX_SLICE_COUNT {
        return Err(MediaError::EncoderInitFailed(format!(
            "slice_count {} exceeds maximum {MAX_SLICE_COUNT}",
            config.slice_count
        )));
    }

    let mut normalized = config.clone();
    if normalized.slice_count == 0 {
        normalized.slice_count = recommended_slice_count(normalized.width, normalized.height);
    }

    let gdr_cycle_frames = if normalized.intra_refresh {
        if normalized.intra_refresh_period_frames == 0 {
            normalized.intra_refresh_period_frames = normalized
                .fps
                .saturating_mul(2)
                .clamp(MIN_GDR_PERIOD_FRAMES as u32, u16::MAX as u32)
                as u16;
        } else if normalized.intra_refresh_period_frames < MIN_GDR_PERIOD_FRAMES {
            return Err(MediaError::EncoderInitFailed(format!(
                "intra_refresh_period_frames {} must be >= {MIN_GDR_PERIOD_FRAMES}",
                normalized.intra_refresh_period_frames
            )));
        }

        let target_cycle = match normalized.path_profile {
            PathProfile::Lan { .. } => DEFAULT_GDR_CYCLE_FRAMES_LAN,
            PathProfile::WanP2p { .. } => DEFAULT_GDR_CYCLE_FRAMES_WAN,
        };
        target_cycle.min(normalized.intra_refresh_period_frames)
    } else {
        0
    };

    let vbv_buffer_bits =
        compute_vbv_buffer_bits(normalized.bitrate_kbps, normalized.fps, normalized.path_profile);
    let max_frame_bytes = match normalized.path_profile {
        PathProfile::Lan { .. } => None,
        PathProfile::WanP2p { .. } => {
            Some(compute_wan_max_frame_bytes(normalized.bitrate_kbps, normalized.fps))
        }
    };

    Ok(ValidatedEncoderPlan {
        normalized,
        gdr_cycle_frames,
        vbv_buffer_bits,
        max_frame_bytes,
    })
}

/// Snapshot of a single frame's position in a Gradual Decoder Refresh (GDR) sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GdrWaveStep {
    pub wave_index: u64,
    pub step_in_cycle: u16,
    pub total_cycle_frames: u16,
}

/// Deterministic Intra-Refresh / GDR rolling wave state tracker (zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GdrWaveProgress {
    enabled: bool,
    period_frames: u16,
    cycle_frames: u16,
    frames_since_period_start: u16,
    wave_counter: u64,
    accelerated_remaining: u16,
}

impl GdrWaveProgress {
    pub fn new(enabled: bool, period_frames: u16, cycle_frames: u16) -> Self {
        let clamped_period = period_frames.max(MIN_GDR_PERIOD_FRAMES);
        let clamped_cycle = if enabled {
            cycle_frames.clamp(1, clamped_period)
        } else {
            0
        };
        Self {
            enabled,
            period_frames: clamped_period,
            cycle_frames: clamped_cycle,
            frames_since_period_start: 0,
            wave_counter: 0,
            accelerated_remaining: 0,
        }
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub const fn period_frames(&self) -> u16 {
        self.period_frames
    }

    pub const fn cycle_frames(&self) -> u16 {
        self.cycle_frames
    }

    pub const fn wave_counter(&self) -> u64 {
        self.wave_counter
    }

    /// Reconfigures GDR cycle length (e.g. tightening from 10 frames on LAN to 8 on WAN).
    pub fn set_cycle_frames(&mut self, cycle_frames: u16) {
        if self.enabled {
            self.cycle_frames = cycle_frames.clamp(1, self.period_frames);
        }
    }

    /// Starts an accelerated GDR refresh wave immediately on the next non-IDR frame.
    pub fn trigger_accelerated_wave(&mut self) {
        if self.enabled && self.cycle_frames > 0 {
            self.accelerated_remaining = self.cycle_frames;
            self.wave_counter = self.wave_counter.saturating_add(1);
        }
    }

    /// Advances the GDR state machine by one encoded frame.
    ///
    /// On an IDR frame, the period resets cleanly without flagging GDR.
    pub fn advance(&mut self, is_idr: bool) -> Option<GdrWaveStep> {
        if !self.enabled || self.cycle_frames == 0 {
            return None;
        }

        if is_idr {
            self.frames_since_period_start = 1;
            self.accelerated_remaining = 0;
            return None;
        }

        if self.accelerated_remaining > 0 {
            let step = self.cycle_frames - self.accelerated_remaining;
            self.accelerated_remaining -= 1;
            return Some(GdrWaveStep {
                wave_index: self.wave_counter,
                step_in_cycle: step,
                total_cycle_frames: self.cycle_frames,
            });
        }

        let pos = self.frames_since_period_start;
        self.frames_since_period_start = (pos + 1) % self.period_frames;

        if pos < self.cycle_frames {
            if pos == 0 {
                self.wave_counter = self.wave_counter.saturating_add(1);
            }
            Some(GdrWaveStep {
                wave_index: self.wave_counter,
                step_in_cycle: pos,
                total_cycle_frames: self.cycle_frames,
            })
        } else {
            None
        }
    }
}

/// Output of [`SoftwareFallbackLimiter::apply`].
#[derive(Debug, Clone)]
pub struct LimitedEncoderConfig {
    pub config: EncoderConfig,
    pub max_threads: u32,
    pub was_clamped: bool,
}

/// Strictly caps [`HardwareBackend::SoftwareFallback`] to the locked resource limits:
/// `<= 1920x1080`, `<= 30 fps`, and `<= 4` threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoftwareFallbackLimiter {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub max_threads: u32,
}

impl Default for SoftwareFallbackLimiter {
    fn default() -> Self {
        Self::locked_defaults()
    }
}

impl SoftwareFallbackLimiter {
    pub const fn locked_defaults() -> Self {
        Self {
            max_width: CPU_FALLBACK_MAX_WIDTH,
            max_height: CPU_FALLBACK_MAX_HEIGHT,
            max_fps: CPU_FALLBACK_MAX_FPS,
            max_threads: CPU_FALLBACK_MAX_THREADS,
        }
    }

    /// Applies hard caps if and only if `backend == HardwareBackend::SoftwareFallback`.
    /// Hardware backends pass through unmodified.
    pub fn apply(
        &self,
        backend: HardwareBackend,
        config: &EncoderConfig,
        requested_threads: u32,
    ) -> LimitedEncoderConfig {
        let mut out = config.clone();
        if backend != HardwareBackend::SoftwareFallback {
            return LimitedEncoderConfig {
                config: out,
                max_threads: requested_threads.max(1),
                was_clamped: false,
            };
        }

        let mut was_clamped = false;

        // Clamp resolution while preserving aspect ratio and even dimensions.
        if out.width > self.max_width || out.height > self.max_height {
            let (scaled_w, scaled_h) = clamp_dimensions_preserving_aspect(
                out.width,
                out.height,
                self.max_width,
                self.max_height,
            );
            out.width = scaled_w;
            out.height = scaled_h;
            was_clamped = true;
        }

        if out.fps > self.max_fps {
            out.fps = self.max_fps;
            was_clamped = true;
        }

        if out.enable_10bit {
            out.enable_10bit = false;
            if out.pixel_format == PixelFormat::P010 {
                out.pixel_format = PixelFormat::Nv12;
            }
            was_clamped = true;
        }

        // Software fallback uses at most 4 slices matching the 4-thread hard cap.
        let clamped_threads = requested_threads.clamp(1, self.max_threads);
        if requested_threads > self.max_threads {
            was_clamped = true;
        }
        if out.slice_count == 0 || u32::from(out.slice_count) > self.max_threads {
            out.slice_count = (self.max_threads as u16).min(DEFAULT_SLICE_COUNT_1080P);
            was_clamped = true;
        }

        // Never weaken the 0 B-frames iron law during software fallback.
        out.zero_reorder_delay = true;

        LimitedEncoderConfig {
            config: out,
            max_threads: clamped_threads,
            was_clamped,
        }
    }

    /// Validates that a configuration complies with software fallback caps without mutating it.
    pub fn validate(
        &self,
        backend: HardwareBackend,
        config: &EncoderConfig,
        threads: u32,
    ) -> Result<(), MediaError> {
        if backend != HardwareBackend::SoftwareFallback {
            return Ok(());
        }
        if config.width > self.max_width || config.height > self.max_height {
            return Err(MediaError::EncoderInitFailed(format!(
                "software fallback dimensions {}x{} exceed cap {}x{}",
                config.width, config.height, self.max_width, self.max_height
            )));
        }
        if config.fps > self.max_fps {
            return Err(MediaError::EncoderInitFailed(format!(
                "software fallback fps {} exceeds cap {}",
                config.fps, self.max_fps
            )));
        }
        if threads == 0 || threads > self.max_threads {
            return Err(MediaError::EncoderInitFailed(format!(
                "software fallback threads {threads} must be in 1..={}",
                self.max_threads
            )));
        }
        Ok(())
    }
}

fn clamp_dimensions_preserving_aspect(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (2, 2);
    }
    let scale_w = f64::from(max_width) / f64::from(width);
    let scale_h = f64::from(max_height) / f64::from(height);
    let scale = scale_w.min(scale_h).min(1.0);

    let mut w = ((f64::from(width) * scale).floor() as u32).clamp(2, max_width);
    let mut h = ((f64::from(height) * scale).floor() as u32).clamp(2, max_height);
    // Align down to even pixels for 4:2:0 hardware/software compatibility.
    w &= !1;
    h &= !1;
    (w.max(2), h.max(2))
}
