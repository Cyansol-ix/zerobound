//! GPU TDR (`DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET`) `<= 300 ms`
//! self-healing coordinator and encoder/decoder hot-reset state machine.
//!
//! Enforces strict 4-phase leak-free rebuild order:
//! 1. [`RecoveryStage::StopFrameSubmission`] — quiesce and stop submitting old GPU frames.
//! 2. [`RecoveryStage::ReleaseDirtyResources`] — destroy stale GPU device/textures/sessions.
//! 3. [`RecoveryStage::RebuildDeviceAndSession`] — recreate GPU device, shared pool & codec.
//! 4. [`RecoveryStage::ForceFirstFrameIdr`] — force first post-recovery frame to emit IDR +
//!    reset GDR wave progression.
//!
//! Zero heap allocation on hot paths: uses a fixed-capacity ring buffer for storm detection
//! and circuit-breaker protection against infinite rebuild loops.

use crate::contract::EncoderConfig;
use crate::imp::backend_ladder::{TDR_MAX_BACKOFF_MS, TdrRecoveryState};
use zb_capture::MediaError;
use zb_proto::{ColorSpace, PixelFormat};

/// Hard SLA ceiling for GPU TDR / hot-reset rebuild duration (`<= 300 ms`).
pub const TDR_RECOVERY_BUDGET_MS: u64 = 300;
/// Hard SLA ceiling in microseconds (`300_000 us`).
pub const TDR_RECOVERY_BUDGET_US: u64 = TDR_RECOVERY_BUDGET_MS * 1_000;

/// Sliding storm detection window (`10 seconds`).
pub const TDR_STORM_WINDOW_US: u64 = 10_000_000;
/// Maximum allowed TDR/reset events inside [`TDR_STORM_WINDOW_US`] before tripping breaker.
pub const TDR_STORM_MAX_EVENTS: usize = 5;
/// Circuit-breaker cooldown interval before permitting a half-open recovery probe (`5 seconds`).
pub const TDR_CIRCUIT_COOLDOWN_US: u64 = 5_000_000;

/// Win32 `DXGI_ERROR_DEVICE_REMOVED` HRESULT (`0x887A0005`).
pub const HRESULT_DXGI_ERROR_DEVICE_REMOVED: u32 = 0x887A_0005;
/// Win32 `DXGI_ERROR_DEVICE_RESET` HRESULT (`0x887A0007`).
pub const HRESULT_DXGI_ERROR_DEVICE_RESET: u32 = 0x887A_0007;
/// Win32 `DXGI_ERROR_DEVICE_HUNG` HRESULT (`0x887A0006`).
pub const HRESULT_DXGI_ERROR_DEVICE_HUNG: u32 = 0x887A_0006;

/// Event that triggered a GPU TDR recovery or encoder/decoder hot reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryTrigger {
    /// `DXGI_ERROR_DEVICE_REMOVED` (GPU driver crash / hot-unplug / TDR).
    DeviceRemoved { hr_code: u32 },
    /// `DXGI_ERROR_DEVICE_RESET` or `DXGI_ERROR_DEVICE_HUNG`.
    DeviceReset { hr_code: u32 },
    /// Display or stream resolution / refresh rate switched live.
    ResolutionOrRefreshChanged { width: u32, height: u32, fps: u32 },
    /// HDR10 <-> SDR mode or color space changed live.
    HdrModeChanged {
        is_hdr: bool,
        color_space: ColorSpace,
    },
    /// Chroma subsampling changed live (e.g. `YUV444 <-> NV12` or `P010`).
    ChromaFormatChanged { pixel_format: PixelFormat },
    /// Hardware decoder session invalidated (`AMediaCodec` / `VTDecompressionSession` / `D3D11VA`).
    DecoderSessionInvalidated { platform_code: i32 },
}

/// Ordered stages of the leak-free GPU recovery state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryStage {
    Idle,
    StopFrameSubmission,
    ReleaseDirtyResources,
    RebuildDeviceAndSession,
    ForceFirstFrameIdr,
    CircuitBreakerOpen,
}

/// Fixed-order stage trace recorded during a successful recovery (zero heap allocation).
pub const FULL_RECOVERY_STAGES: [RecoveryStage; 4] = [
    RecoveryStage::StopFrameSubmission,
    RecoveryStage::ReleaseDirtyResources,
    RecoveryStage::RebuildDeviceAndSession,
    RecoveryStage::ForceFirstFrameIdr,
];

/// Platform-agnostic lifecycle hooks executed strictly in order by [`TdrRecoveryCoordinator`].
pub trait HotResetPipelineHooks {
    /// Phase 1: Stop submitting old frames to the stale GPU/codec pipeline.
    fn stop_old_frame_submission(&mut self) -> Result<(), MediaError>;
    /// Phase 2: Release all dirty GPU textures, shared handles, swapchains, and codec sessions.
    fn release_dirty_resources(&mut self) -> Result<(), MediaError>;
    /// Phase 3: Recreate GPU device, shared texture pool, and hardware encoder/decoder session.
    fn rebuild_device_and_session(&mut self, trigger: RecoveryTrigger) -> Result<(), MediaError>;
    /// Phase 4: Arm the rebuilt encoder/decoder so the very first frame outputs IDR + resets GDR.
    fn mark_force_first_frame_idr(&mut self) -> Result<(), MediaError>;
}

/// Result summary emitted after a completed GPU TDR or hot-reset cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    pub trigger: RecoveryTrigger,
    pub elapsed_us: u64,
    pub within_300ms_budget: bool,
    pub force_idr_required: bool,
    pub intra_refresh_reset: bool,
    pub stages_executed: [RecoveryStage; 4],
    pub recovery_epoch: u64,
}

/// Telemetry snapshot of [`TdrRecoveryCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TdrCoordinatorStats {
    pub stage: RecoveryStage,
    pub recovery_epoch: u64,
    pub total_recoveries: u64,
    pub within_budget_recoveries: u64,
    pub budget_violations: u64,
    pub failed_rebuilds: u64,
    pub storm_breaker_trips: u64,
    pub pending_force_idr: bool,
}

/// Coordinates GPU TDR (`<= 300 ms`) recovery and live encoder/decoder hot resets with
/// circuit-breaker storm protection and zero heap allocations.
#[derive(Debug, Clone)]
pub struct TdrRecoveryCoordinator {
    stage: RecoveryStage,
    backoff: TdrRecoveryState,
    storm_window_us: u64,
    storm_max_events: usize,
    cooldown_us: u64,
    /// Fixed ring buffer of recent recovery timestamps (microseconds) — zero heap allocation.
    recent_events_us: [u64; 16],
    recent_event_count: usize,
    recent_event_head: usize,
    circuit_open_until_us: Option<u64>,
    recovery_epoch: u64,
    total_recoveries: u64,
    within_budget_recoveries: u64,
    budget_violations: u64,
    failed_rebuilds: u64,
    storm_breaker_trips: u64,
    pending_force_idr: bool,
}

impl Default for TdrRecoveryCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl TdrRecoveryCoordinator {
    pub const fn new() -> Self {
        Self::with_storm_policy(
            TDR_STORM_WINDOW_US,
            TDR_STORM_MAX_EVENTS,
            TDR_CIRCUIT_COOLDOWN_US,
        )
    }

    pub const fn with_storm_policy(
        storm_window_us: u64,
        storm_max_events: usize,
        cooldown_us: u64,
    ) -> Self {
        let clamped_max = if storm_max_events == 0 {
            1
        } else if storm_max_events > 16 {
            16
        } else {
            storm_max_events
        };
        Self {
            stage: RecoveryStage::Idle,
            backoff: TdrRecoveryState::with_policy(25, TDR_MAX_BACKOFF_MS, 6),
            storm_window_us,
            storm_max_events: clamped_max,
            cooldown_us,
            recent_events_us: [0u64; 16],
            recent_event_count: 0,
            recent_event_head: 0,
            circuit_open_until_us: None,
            recovery_epoch: 0,
            total_recoveries: 0,
            within_budget_recoveries: 0,
            budget_violations: 0,
            failed_rebuilds: 0,
            storm_breaker_trips: 0,
            pending_force_idr: false,
        }
    }

    pub const fn stage(&self) -> RecoveryStage {
        self.stage
    }

    pub const fn recovery_epoch(&self) -> u64 {
        self.recovery_epoch
    }

    pub const fn is_circuit_breaker_open(&self, now_us: u64) -> bool {
        match self.circuit_open_until_us {
            Some(until) => now_us < until,
            None => false,
        }
    }

    pub const fn stats(&self) -> TdrCoordinatorStats {
        TdrCoordinatorStats {
            stage: self.stage,
            recovery_epoch: self.recovery_epoch,
            total_recoveries: self.total_recoveries,
            within_budget_recoveries: self.within_budget_recoveries,
            budget_violations: self.budget_violations,
            failed_rebuilds: self.failed_rebuilds,
            storm_breaker_trips: self.storm_breaker_trips,
            pending_force_idr: self.pending_force_idr,
        }
    }

    /// Consumes the post-recovery `force_idr` flag on the first frame submitted after rebuild.
    #[inline]
    pub fn consume_force_idr_flag(&mut self) -> bool {
        let pending = self.pending_force_idr;
        self.pending_force_idr = false;
        pending
    }

    /// Returns `true` if `err` represents a GPU device removal / reset (TDR) condition.
    #[inline]
    pub const fn is_device_removed_or_reset(err: &MediaError) -> bool {
        matches!(err, MediaError::DeviceLost(_))
    }

    /// Classifies a [`MediaError`] into a [`RecoveryTrigger`] if it requires GPU/session recovery.
    pub const fn classify_media_error(err: &MediaError) -> Option<RecoveryTrigger> {
        match err {
            MediaError::DeviceLost(code) => {
                if *code == HRESULT_DXGI_ERROR_DEVICE_RESET
                    || *code == HRESULT_DXGI_ERROR_DEVICE_HUNG
                {
                    Some(RecoveryTrigger::DeviceReset { hr_code: *code })
                } else {
                    Some(RecoveryTrigger::DeviceRemoved { hr_code: *code })
                }
            }
            MediaError::DesktopAccessLost => Some(RecoveryTrigger::DeviceReset {
                hr_code: HRESULT_DXGI_ERROR_DEVICE_RESET,
            }),
            MediaError::DecoderInitFailed(_) => Some(RecoveryTrigger::DecoderSessionInvalidated {
                platform_code: -1,
            }),
            _ => None,
        }
    }

    /// Detects whether changing from `prev` to `next` requires a live encoder hot reset
    /// (resolution/FPS, HDR10<->SDR, or YUV444<->420 switch).
    pub const fn detect_hot_reset_trigger(
        prev: &EncoderConfig,
        next: &EncoderConfig,
        prev_hdr: bool,
        next_hdr: bool,
        next_color_space: ColorSpace,
    ) -> Option<RecoveryTrigger> {
        if prev.width != next.width || prev.height != next.height || prev.fps != next.fps {
            return Some(RecoveryTrigger::ResolutionOrRefreshChanged {
                width: next.width,
                height: next.height,
                fps: next.fps,
            });
        }
        if prev_hdr != next_hdr || prev.enable_10bit != next.enable_10bit {
            return Some(RecoveryTrigger::HdrModeChanged {
                is_hdr: next_hdr,
                color_space: next_color_space,
            });
        }
        if prev.pixel_format as u8 != next.pixel_format as u8 {
            return Some(RecoveryTrigger::ChromaFormatChanged {
                pixel_format: next.pixel_format,
            });
        }
        None
    }

    /// Manually resets the storm circuit breaker (e.g. upon explicit user reconnect).
    pub fn reset_circuit_breaker(&mut self) {
        self.circuit_open_until_us = None;
        self.recent_event_count = 0;
        self.recent_event_head = 0;
        self.stage = RecoveryStage::Idle;
        self.backoff.reset();
    }

    /// Executes the strict 4-phase GPU TDR / hot-reset sequence with storm protection and
    /// `<= 300 ms` budget tracking.
    ///
    /// Guarantees:
    /// - If the storm circuit breaker is open, aborts immediately without spinning.
    /// - Always stops old frame submission and releases dirty resources BEFORE rebuilding.
    /// - On rebuild failure, dirty resources have already been released (zero leak), and
    ///   exponential backoff (`<= 300 ms`) is updated.
    /// - On rebuild success, forces first post-recovery frame to emit IDR and resets GDR.
    pub fn execute_recovery<C>(
        &mut self,
        trigger: RecoveryTrigger,
        mut clock_us: C,
        hooks: &mut dyn HotResetPipelineHooks,
    ) -> Result<RecoveryReport, MediaError>
    where
        C: FnMut() -> u64,
    {
        let start_us = clock_us();

        // Check storm circuit breaker before touching hardware resources.
        if let Some(until_us) = self.circuit_open_until_us {
            if start_us < until_us {
                self.stage = RecoveryStage::CircuitBreakerOpen;
                return Err(MediaError::DeviceLost(HRESULT_DXGI_ERROR_DEVICE_REMOVED));
            }
            // Cooldown elapsed: half-open probe resets recent window.
            self.circuit_open_until_us = None;
            self.recent_event_count = 0;
            self.recent_event_head = 0;
        }

        // Only fault-driven triggers count toward TDR storm circuit-breaking; planned user
        // resolution/HDR/chroma switches do not falsely trip the fault storm breaker.
        let is_fault_trigger = matches!(
            trigger,
            RecoveryTrigger::DeviceRemoved { .. }
                | RecoveryTrigger::DeviceReset { .. }
                | RecoveryTrigger::DecoderSessionInvalidated { .. }
        );
        if is_fault_trigger && self.record_fault_and_check_storm(start_us) {
            self.stage = RecoveryStage::CircuitBreakerOpen;
            self.circuit_open_until_us = Some(start_us.saturating_add(self.cooldown_us));
            self.storm_breaker_trips = self.storm_breaker_trips.saturating_add(1);
            tracing::error!(
                ?trigger,
                window_us = self.storm_window_us,
                max_events = self.storm_max_events,
                "GPU TDR storm detected; circuit breaker opened"
            );
            return Err(MediaError::DeviceLost(HRESULT_DXGI_ERROR_DEVICE_REMOVED));
        }

        // Phase 1: Stop old frame submission.
        self.stage = RecoveryStage::StopFrameSubmission;
        if let Err(err) = hooks.stop_old_frame_submission() {
            self.stage = RecoveryStage::Idle;
            return Err(err);
        }

        // Phase 2: Release dirty GPU / codec resources (must run before rebuild to prevent leaks).
        self.stage = RecoveryStage::ReleaseDirtyResources;
        if let Err(err) = hooks.release_dirty_resources() {
            self.stage = RecoveryStage::Idle;
            return Err(err);
        }

        // Phase 3: Rebuild GPU device, shared texture pool, and codec session.
        self.stage = RecoveryStage::RebuildDeviceAndSession;
        if let Err(err) = hooks.rebuild_device_and_session(trigger) {
            self.failed_rebuilds = self.failed_rebuilds.saturating_add(1);
            let now_us = clock_us();
            let _ = self.backoff.on_media_error(&err, now_us);
            self.stage = RecoveryStage::Idle;
            return Err(err);
        }

        // Phase 4: Arm forced first-frame IDR + Intra-Refresh wave reset.
        self.stage = RecoveryStage::ForceFirstFrameIdr;
        if let Err(err) = hooks.mark_force_first_frame_idr() {
            self.stage = RecoveryStage::Idle;
            return Err(err);
        }
        self.pending_force_idr = true;

        let end_us = clock_us();
        let elapsed_us = end_us.saturating_sub(start_us);
        let within_budget = elapsed_us <= TDR_RECOVERY_BUDGET_US;

        self.recovery_epoch = self.recovery_epoch.saturating_add(1);
        self.total_recoveries = self.total_recoveries.saturating_add(1);
        if within_budget {
            self.within_budget_recoveries = self.within_budget_recoveries.saturating_add(1);
        } else {
            self.budget_violations = self.budget_violations.saturating_add(1);
            tracing::warn!(
                ?trigger,
                elapsed_us,
                budget_us = TDR_RECOVERY_BUDGET_US,
                "GPU TDR/hot-reset recovery exceeded 300ms SLA budget"
            );
        }

        self.backoff.on_rebuild_succeeded();
        self.stage = RecoveryStage::Idle;

        Ok(RecoveryReport {
            trigger,
            elapsed_us,
            within_300ms_budget: within_budget,
            force_idr_required: true,
            intra_refresh_reset: true,
            stages_executed: FULL_RECOVERY_STAGES,
            recovery_epoch: self.recovery_epoch,
        })
    }

    fn record_fault_and_check_storm(&mut self, now_us: u64) -> bool {
        // Prune timestamps outside the sliding window.
        let cutoff = now_us.saturating_sub(self.storm_window_us);
        while self.recent_event_count > 0 {
            let oldest = self.recent_events_us[self.recent_event_head];
            if oldest < cutoff {
                self.recent_event_head = (self.recent_event_head + 1) % self.recent_events_us.len();
                self.recent_event_count -= 1;
            } else {
                break;
            }
        }

        if self.recent_event_count >= self.storm_max_events {
            return true;
        }

        let insert_idx =
            (self.recent_event_head + self.recent_event_count) % self.recent_events_us.len();
        self.recent_events_us[insert_idx] = now_us;
        self.recent_event_count += 1;
        false
    }
}
