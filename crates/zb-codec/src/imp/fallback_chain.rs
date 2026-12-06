//! Multi-vendor hardware encoder/decoder fallback chain with strict hardware-first
//! priority probing and last-resort resource-capped `CpuFallback`.
//!
//! Enforces `AGENTS.md §4.1` & `§4.2`:
//! - Windows encode ladder: `Nvenc -> Amf -> IntelVpl -> MediaFoundation -> CpuFallback`.
//! - macOS encode ladder: `VideoToolbox -> CpuFallback`.
//! - Android client decode ladder: `AMediaCodec` hardware direct-bind ONLY (no CPU decode fallback).
//! - `SoftwareFallback` (`CpuFallback`) is ONLY permitted when ALL hardware backends on the
//!   target platform fail initialization, and is unconditionally hard-capped to
//!   `<= 1920x1080`, `<= 30 fps`, `<= 4` CPU threads, 8-bit 4:2:0, and `zero_reorder_delay = true`
//!   (0 B-frames).

use crate::contract::{
    CPU_FALLBACK_MAX_FPS, CPU_FALLBACK_MAX_HEIGHT, CPU_FALLBACK_MAX_THREADS,
    CPU_FALLBACK_MAX_WIDTH, EncoderConfig,
};
use crate::imp::backend_ladder::TargetPlatform;
use crate::imp::config_guard::{
    LimitedEncoderConfig, SoftwareFallbackLimiter, validate_low_latency_config,
};
use zb_capture::MediaError;
use zb_proto::HardwareBackend;

/// Strict Windows hardware-first encoding priority order (Nvenc -> Amf -> IntelVpl -> MF -> CpuFallback).
pub const WINDOWS_ENCODE_FALLBACK_ORDER: &[HardwareBackend] = &[
    HardwareBackend::WindowsNvenc,
    HardwareBackend::WindowsAmf,
    HardwareBackend::WindowsIntelVpl,
    HardwareBackend::WindowsMediaFoundation,
    HardwareBackend::SoftwareFallback,
];

/// Strict macOS hardware-first encoding priority order (VideoToolbox -> CpuFallback).
pub const MACOS_ENCODE_FALLBACK_ORDER: &[HardwareBackend] = &[
    HardwareBackend::MacOsVideoToolbox,
    HardwareBackend::SoftwareFallback,
];

/// Strict Android encoding ladder (AMediaCodec -> CpuFallback).
pub const ANDROID_ENCODE_FALLBACK_ORDER: &[HardwareBackend] = &[
    HardwareBackend::AndroidMediaCodec,
    HardwareBackend::SoftwareFallback,
];

/// Strict Windows hardware-only client decode order (no CPU decode fallback on main path).
pub const WINDOWS_DECODE_HARDWARE_ORDER: &[HardwareBackend] = &[
    HardwareBackend::WindowsMediaFoundation,
    HardwareBackend::WindowsNvenc,
    HardwareBackend::WindowsIntelVpl,
    HardwareBackend::WindowsAmf,
];

/// Strict macOS hardware-only client decode order (`VTDecompressionSession` -> `IOSurface`).
pub const MACOS_DECODE_HARDWARE_ORDER: &[HardwareBackend] =
    &[HardwareBackend::MacOsVideoToolbox];

/// Strict Android hardware-only client decode order (`AMediaCodec` -> `ANativeWindow` HWC).
pub const ANDROID_DECODE_HARDWARE_ORDER: &[HardwareBackend] =
    &[HardwareBackend::AndroidMediaCodec];

/// Pipeline role controlling whether capped `CpuFallback` is legally permitted as a last resort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackRole {
    /// Host video encoding: hardware-first ladder with last-resort capped `CpuFallback`.
    HostEncode,
    /// Client video decoding: strictly hardware zero-copy only; NEVER degrades to CPU decode.
    ClientDecode,
}

/// Returns `true` if `backend` is a dedicated GPU/VPU hardware accelerator.
#[inline]
pub const fn is_hardware_backend(backend: HardwareBackend) -> bool {
    !matches!(backend, HardwareBackend::SoftwareFallback)
}

/// Immutable descriptor of the locked `CpuFallback` resource caps (`AGENTS.md §4.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuFallbackCaps {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub max_threads: u32,
    pub zero_reorder_delay: bool,
}

impl CpuFallbackCaps {
    pub const LOCKED: Self = Self {
        max_width: CPU_FALLBACK_MAX_WIDTH,
        max_height: CPU_FALLBACK_MAX_HEIGHT,
        max_fps: CPU_FALLBACK_MAX_FPS,
        max_threads: CPU_FALLBACK_MAX_THREADS,
        zero_reorder_delay: true,
    };
}

/// Telemetry record for a single backend initialization probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendProbeAttempt {
    pub backend: HardwareBackend,
    pub succeeded: bool,
    pub error_detail: Option<String>,
    pub probe_elapsed_us: u64,
}

/// Complete outcome of running [`MultiVendorFallbackChain::probe_and_select`].
#[derive(Debug)]
pub struct FallbackSelectionReport<E> {
    pub instance: E,
    pub selected_backend: HardwareBackend,
    pub effective_config: LimitedEncoderConfig,
    pub is_degraded_cpu_fallback: bool,
    pub probe_trace: Vec<BackendProbeAttempt>,
    pub degradation_warning: Option<String>,
}

/// Strict multi-vendor probe & fallback coordinator.
#[derive(Debug, Clone)]
pub struct MultiVendorFallbackChain {
    platform: TargetPlatform,
    role: FallbackRole,
    candidates: &'static [HardwareBackend],
    active_backend: Option<HardwareBackend>,
    hardware_exhausted: bool,
}

impl MultiVendorFallbackChain {
    /// Creates a fallback chain for `platform` and `role` with locked priority ordering.
    pub const fn new(platform: TargetPlatform, role: FallbackRole) -> Self {
        let candidates = match (platform, role) {
            (TargetPlatform::Windows, FallbackRole::HostEncode) => WINDOWS_ENCODE_FALLBACK_ORDER,
            (TargetPlatform::MacOs, FallbackRole::HostEncode) => MACOS_ENCODE_FALLBACK_ORDER,
            (TargetPlatform::Android, FallbackRole::HostEncode) => ANDROID_ENCODE_FALLBACK_ORDER,
            (TargetPlatform::Other, FallbackRole::HostEncode) => {
                &[HardwareBackend::SoftwareFallback]
            }
            (TargetPlatform::Windows, FallbackRole::ClientDecode) => WINDOWS_DECODE_HARDWARE_ORDER,
            (TargetPlatform::MacOs, FallbackRole::ClientDecode) => MACOS_DECODE_HARDWARE_ORDER,
            (TargetPlatform::Android, FallbackRole::ClientDecode) => ANDROID_DECODE_HARDWARE_ORDER,
            (TargetPlatform::Other, FallbackRole::ClientDecode) => &[],
        };

        Self {
            platform,
            role,
            candidates,
            active_backend: None,
            hardware_exhausted: false,
        }
    }

    pub const fn for_host_encode(platform: TargetPlatform) -> Self {
        Self::new(platform, FallbackRole::HostEncode)
    }

    pub const fn for_client_decode(platform: TargetPlatform) -> Self {
        Self::new(platform, FallbackRole::ClientDecode)
    }

    pub const fn for_current_host() -> Self {
        Self::for_host_encode(TargetPlatform::current())
    }

    pub const fn platform(&self) -> TargetPlatform {
        self.platform
    }

    pub const fn role(&self) -> FallbackRole {
        self.role
    }

    pub const fn candidates(&self) -> &'static [HardwareBackend] {
        self.candidates
    }

    pub const fn active_backend(&self) -> Option<HardwareBackend> {
        self.active_backend
    }

    pub const fn hardware_exhausted(&self) -> bool {
        self.hardware_exhausted
    }

    /// Resets selection state back to the top hardware backend (e.g. after GPU TDR recovery).
    pub fn reset_to_hardware_primary(&mut self) {
        self.active_backend = None;
        self.hardware_exhausted = false;
    }

    /// Applies and verifies the locked `CpuFallback` caps (`1080p / 30fps / 4 threads / 0 B-frame`).
    pub fn enforce_cpu_fallback_caps(
        config: &EncoderConfig,
        requested_threads: u32,
    ) -> Result<LimitedEncoderConfig, MediaError> {
        let plan = validate_low_latency_config(config)?;
        let limiter = SoftwareFallbackLimiter::locked_defaults();
        let limited = limiter.apply(
            HardwareBackend::SoftwareFallback,
            &plan.normalized,
            requested_threads,
        );
        limiter.validate(
            HardwareBackend::SoftwareFallback,
            &limited.config,
            limited.max_threads,
        )?;
        if !limited.config.zero_reorder_delay {
            return Err(MediaError::EncoderInitFailed(
                "CpuFallback violated 0 B-frame invariant".into(),
            ));
        }
        Ok(limited)
    }

    /// Probes every hardware backend in strict priority order before ever considering
    /// last-resort `CpuFallback`.
    ///
    /// Guarantees:
    /// 1. B-frame configurations (`zero_reorder_delay == false`) are rejected up front.
    /// 2. If any hardware backend succeeds, `CpuFallback` is NEVER invoked.
    /// 3. For `FallbackRole::ClientDecode`, `SoftwareFallback` is NEVER invoked.
    /// 4. If all hardware backends fail during `HostEncode`, `SoftwareFallback` receives a
    ///    strictly capped configuration (`<= 1920x1080`, `<= 30 fps`, `<= 4` threads, 0 B-frame).
    pub fn probe_and_select<E, F>(
        &mut self,
        base_config: &EncoderConfig,
        requested_threads: u32,
        mut try_init: F,
    ) -> Result<FallbackSelectionReport<E>, MediaError>
    where
        F: FnMut(HardwareBackend, &LimitedEncoderConfig) -> Result<E, MediaError>,
    {
        self.probe_and_select_with_clock(base_config, requested_threads, || 0, |b, c| {
            try_init(b, c)
        })
    }

    /// Same as [`Self::probe_and_select`], recording microsecond probe durations via `clock_us`.
    pub fn probe_and_select_with_clock<E, C, F>(
        &mut self,
        base_config: &EncoderConfig,
        requested_threads: u32,
        mut clock_us: C,
        mut try_init: F,
    ) -> Result<FallbackSelectionReport<E>, MediaError>
    where
        C: FnMut() -> u64,
        F: FnMut(HardwareBackend, &LimitedEncoderConfig) -> Result<E, MediaError>,
    {
        let validated = validate_low_latency_config(base_config)?;
        let limiter = SoftwareFallbackLimiter::locked_defaults();

        self.active_backend = None;
        self.hardware_exhausted = false;

        let mut trace = Vec::with_capacity(self.candidates.len());
        let mut hardware_attempted: usize = 0;
        let mut hardware_failed: usize = 0;

        for &backend in self.candidates {
            if !is_hardware_backend(backend) {
                if self.role == FallbackRole::ClientDecode {
                    return Err(MediaError::DecoderInitFailed(
                        "software fallback is forbidden on client decode path".into(),
                    ));
                }
                // Iron-law guard: SoftwareFallback is ONLY legal after every hardware candidate failed.
                let expected_hw_count = self
                    .candidates
                    .iter()
                    .filter(|&&b| is_hardware_backend(b))
                    .count();
                if hardware_attempted < expected_hw_count || hardware_failed < expected_hw_count {
                    return Err(MediaError::EncoderInitFailed(
                        "attempted CpuFallback before exhausting all hardware backends".into(),
                    ));
                }
                self.hardware_exhausted = true;
            } else {
                hardware_attempted += 1;
            }

            let effective = if is_hardware_backend(backend) {
                limiter.apply(backend, &validated.normalized, requested_threads)
            } else {
                Self::enforce_cpu_fallback_caps(&validated.normalized, requested_threads)?
            };

            let start_us = clock_us();
            match try_init(backend, &effective) {
                Ok(instance) => {
                    let elapsed_us = clock_us().saturating_sub(start_us);
                    trace.push(BackendProbeAttempt {
                        backend,
                        succeeded: true,
                        error_detail: None,
                        probe_elapsed_us: elapsed_us,
                    });
                    self.active_backend = Some(backend);
                    let is_cpu = !is_hardware_backend(backend);
                    let warning = if is_cpu {
                        Some(format!(
                            "All hardware encoders failed on {:?}; degraded to capped CpuFallback ({}x{}@{}fps, {} threads, 0 B-frames)",
                            self.platform,
                            effective.config.width,
                            effective.config.height,
                            effective.config.fps,
                            effective.max_threads
                        ))
                    } else {
                        None
                    };
                    if let Some(ref msg) = warning {
                        tracing::warn!("{msg}");
                    }
                    return Ok(FallbackSelectionReport {
                        instance,
                        selected_backend: backend,
                        effective_config: effective,
                        is_degraded_cpu_fallback: is_cpu,
                        probe_trace: trace,
                        degradation_warning: warning,
                    });
                }
                Err(err) => {
                    let elapsed_us = clock_us().saturating_sub(start_us);
                    if is_hardware_backend(backend) {
                        hardware_failed += 1;
                    }
                    tracing::warn!(
                        ?backend,
                        platform = ?self.platform,
                        role = ?self.role,
                        error = %err,
                        "backend initialization failed; advancing fallback chain"
                    );
                    trace.push(BackendProbeAttempt {
                        backend,
                        succeeded: false,
                        error_detail: Some(err.to_string()),
                        probe_elapsed_us: elapsed_us,
                    });
                }
            }
        }

        self.hardware_exhausted = true;
        match self.role {
            FallbackRole::HostEncode => Err(MediaError::EncoderInitFailed(format!(
                "all encoder backends exhausted for {:?} ({} attempts)",
                self.platform,
                trace.len()
            ))),
            FallbackRole::ClientDecode => Err(MediaError::DecoderInitFailed(format!(
                "all hardware decoder backends exhausted for {:?} ({} attempts)",
                self.platform,
                trace.len()
            ))),
        }
    }
}
