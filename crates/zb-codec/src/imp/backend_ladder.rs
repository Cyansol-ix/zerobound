//! Hardware encoder fallback ladder state machine and GPU TDR (`DeviceLost`)
//! exponential backoff rebuild scheduler (`<= 300 ms`).

use crate::contract::EncoderConfig;
use crate::imp::config_guard::{
    LimitedEncoderConfig, SoftwareFallbackLimiter, validate_low_latency_config,
};
use zb_capture::MediaError;
use zb_proto::HardwareBackend;

/// Windows encoder priority ladder: NVENC -> AMF -> Intel VPL -> MF -> capped SoftwareFallback.
pub const WINDOWS_ENCODER_LADDER: &[HardwareBackend] = &[
    HardwareBackend::WindowsNvenc,
    HardwareBackend::WindowsAmf,
    HardwareBackend::WindowsIntelVpl,
    HardwareBackend::WindowsMediaFoundation,
    HardwareBackend::SoftwareFallback,
];

/// macOS encoder priority ladder: VideoToolbox -> capped SoftwareFallback.
pub const MACOS_ENCODER_LADDER: &[HardwareBackend] = &[
    HardwareBackend::MacOsVideoToolbox,
    HardwareBackend::SoftwareFallback,
];

/// Android encoder priority ladder: AMediaCodec -> capped SoftwareFallback.
pub const ANDROID_ENCODER_LADDER: &[HardwareBackend] = &[
    HardwareBackend::AndroidMediaCodec,
    HardwareBackend::SoftwareFallback,
];

/// Fallback ladder for targets without a dedicated hardware encoder backend.
pub const OTHER_ENCODER_LADDER: &[HardwareBackend] = &[HardwareBackend::SoftwareFallback];

/// Initial backoff delay on first GPU `MediaError::DeviceLost` (TDR).
pub const TDR_INITIAL_BACKOFF_MS: u64 = 25;
/// Hard ceiling on TDR exponential backoff delay (`<= 300 ms`).
pub const TDR_MAX_BACKOFF_MS: u64 = 300;
/// Default maximum consecutive TDR rebuild attempts before escalating to exhausted.
pub const TDR_MAX_CONSECUTIVE_RETRIES: u32 = 6;

/// Target platform selector for [`BackendLadder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPlatform {
    Windows,
    MacOs,
    Android,
    Other,
}

impl TargetPlatform {
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "android")]
        {
            Self::Android
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "android")))]
        {
            Self::Other
        }
    }

    pub const fn encoder_ladder(self) -> &'static [HardwareBackend] {
        match self {
            Self::Windows => WINDOWS_ENCODER_LADDER,
            Self::MacOs => MACOS_ENCODER_LADDER,
            Self::Android => ANDROID_ENCODER_LADDER,
            Self::Other => OTHER_ENCODER_LADDER,
        }
    }
}

/// Deterministic hardware-first encoder fallback ladder state machine.
#[derive(Debug, Clone)]
pub struct BackendLadder {
    platform: TargetPlatform,
    candidates: &'static [HardwareBackend],
    current_index: usize,
    failed_mask: u8,
    active_backend: Option<HardwareBackend>,
}

impl BackendLadder {
    pub const fn for_platform(platform: TargetPlatform) -> Self {
        Self {
            platform,
            candidates: platform.encoder_ladder(),
            current_index: 0,
            failed_mask: 0,
            active_backend: None,
        }
    }

    pub const fn for_current_platform() -> Self {
        Self::for_platform(TargetPlatform::current())
    }

    pub const fn platform(&self) -> TargetPlatform {
        self.platform
    }

    pub const fn candidates(&self) -> &'static [HardwareBackend] {
        self.candidates
    }

    pub fn current_candidate(&self) -> Option<HardwareBackend> {
        self.candidates.get(self.current_index).copied()
    }

    pub const fn active_backend(&self) -> Option<HardwareBackend> {
        self.active_backend
    }

    pub const fn is_software_fallback(&self) -> bool {
        matches!(self.active_backend, Some(HardwareBackend::SoftwareFallback))
    }

    /// Marks the current candidate as active once initialized cleanly.
    pub fn mark_active(&mut self) -> Option<HardwareBackend> {
        let backend = self.current_candidate()?;
        self.active_backend = Some(backend);
        Some(backend)
    }

    /// Records failure of the current candidate and advances to the next tier.
    pub fn record_failure_and_advance(&mut self) -> Option<HardwareBackend> {
        if self.current_index < self.candidates.len() {
            if self.current_index < 8 {
                self.failed_mask |= 1u8 << self.current_index;
            }
            self.current_index += 1;
        }
        self.active_backend = None;
        self.current_candidate()
    }

    /// Resets the ladder back to the highest-priority hardware backend (e.g. after TDR recovery).
    pub fn reset(&mut self) {
        self.current_index = 0;
        self.failed_mask = 0;
        self.active_backend = None;
    }

    /// Walks the platform ladder in strict priority order, validating `base_config`
    /// (rejecting B-frames) and applying [`SoftwareFallbackLimiter`] automatically
    /// if the ladder reaches [`HardwareBackend::SoftwareFallback`].
    pub fn select_with<E, F>(
        &mut self,
        base_config: &EncoderConfig,
        requested_threads: u32,
        mut try_init: F,
    ) -> Result<(E, HardwareBackend, LimitedEncoderConfig), MediaError>
    where
        F: FnMut(HardwareBackend, &LimitedEncoderConfig) -> Result<E, MediaError>,
    {
        let plan = validate_low_latency_config(base_config)?;
        let limiter = SoftwareFallbackLimiter::locked_defaults();

        while let Some(backend) = self.current_candidate() {
            let limited = limiter.apply(backend, &plan.normalized, requested_threads);
            match try_init(backend, &limited) {
                Ok(encoder) => {
                    self.active_backend = Some(backend);
                    return Ok((encoder, backend, limited));
                }
                Err(err) => {
                    tracing::warn!(
                        ?backend,
                        error = %err,
                        "hardware encoder backend failed initialization; advancing fallback ladder"
                    );
                    self.record_failure_and_advance();
                }
            }
        }

        Err(MediaError::EncoderInitFailed(format!(
            "all encoder backends exhausted for platform {:?}",
            self.platform
        )))
    }
}

/// Phase of GPU Timeout Detection & Recovery (`MediaError::DeviceLost`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TdrPhase {
    Healthy,
    ScheduledRebuild {
        attempt: u32,
        ready_at_us: u64,
        backoff_ms: u64,
    },
    Exhausted {
        attempts: u32,
        last_device_error: u32,
    },
}

/// Exponential backoff rebuild scheduler for GPU `MediaError::DeviceLost` (TDR) events.
///
/// Strictly enforces `backoff_ms <= TDR_MAX_BACKOFF_MS` (300 ms) so GPU pipeline
/// recovery never stalls session responsiveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TdrRecoveryState {
    phase: TdrPhase,
    consecutive_failures: u32,
    total_recoveries: u64,
    initial_backoff_ms: u64,
    max_backoff_ms: u64,
    max_retries: u32,
}

impl Default for TdrRecoveryState {
    fn default() -> Self {
        Self::new()
    }
}

impl TdrRecoveryState {
    pub const fn new() -> Self {
        Self {
            phase: TdrPhase::Healthy,
            consecutive_failures: 0,
            total_recoveries: 0,
            initial_backoff_ms: TDR_INITIAL_BACKOFF_MS,
            max_backoff_ms: TDR_MAX_BACKOFF_MS,
            max_retries: TDR_MAX_CONSECUTIVE_RETRIES,
        }
    }

    /// Creates a custom TDR policy while strictly clamping `max_backoff_ms <= 300 ms`.
    pub const fn with_policy(initial_backoff_ms: u64, max_backoff_ms: u64, max_retries: u32) -> Self {
        let clamped_max = if max_backoff_ms == 0 {
            1
        } else if max_backoff_ms > TDR_MAX_BACKOFF_MS {
            TDR_MAX_BACKOFF_MS
        } else {
            max_backoff_ms
        };
        let clamped_init = if initial_backoff_ms == 0 {
            1
        } else if initial_backoff_ms > clamped_max {
            clamped_max
        } else {
            initial_backoff_ms
        };
        let clamped_retries = if max_retries == 0 { 1 } else { max_retries };

        Self {
            phase: TdrPhase::Healthy,
            consecutive_failures: 0,
            total_recoveries: 0,
            initial_backoff_ms: clamped_init,
            max_backoff_ms: clamped_max,
            max_retries: clamped_retries,
        }
    }

    pub const fn phase(&self) -> TdrPhase {
        self.phase
    }

    pub const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub const fn total_recoveries(&self) -> u64 {
        self.total_recoveries
    }

    pub const fn max_backoff_ms(&self) -> u64 {
        self.max_backoff_ms
    }

    /// Handles a [`MediaError`]. Returns `Some(TdrPhase)` for [`MediaError::DeviceLost`],
    /// or `None` for non-TDR errors.
    pub fn on_media_error(&mut self, err: &MediaError, now_us: u64) -> Option<TdrPhase> {
        let MediaError::DeviceLost(device_code) = err else {
            return None;
        };

        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures > self.max_retries {
            self.phase = TdrPhase::Exhausted {
                attempts: self.consecutive_failures,
                last_device_error: *device_code,
            };
            return Some(self.phase);
        }

        let shift = self.consecutive_failures.saturating_sub(1).min(16);
        let backoff_ms = self
            .initial_backoff_ms
            .saturating_mul(1u64 << shift)
            .min(self.max_backoff_ms);
        let ready_at_us = now_us.saturating_add(backoff_ms.saturating_mul(1000));

        self.phase = TdrPhase::ScheduledRebuild {
            attempt: self.consecutive_failures,
            ready_at_us,
            backoff_ms,
        };
        Some(self.phase)
    }

    /// Returns `true` when a scheduled GPU rebuild backoff window has elapsed.
    pub const fn is_rebuild_due(&self, now_us: u64) -> bool {
        match self.phase {
            TdrPhase::ScheduledRebuild { ready_at_us, .. } => now_us >= ready_at_us,
            TdrPhase::Healthy | TdrPhase::Exhausted { .. } => false,
        }
    }

    /// Marks the GPU device + encoder pipeline rebuild as successful.
    pub fn on_rebuild_succeeded(&mut self) {
        self.phase = TdrPhase::Healthy;
        self.consecutive_failures = 0;
        self.total_recoveries = self.total_recoveries.saturating_add(1);
    }

    /// Resets an exhausted state (e.g., when the user manually reconnects).
    pub fn reset(&mut self) {
        self.phase = TdrPhase::Healthy;
        self.consecutive_failures = 0;
    }
}
