//! Static-frame zero-FPS power-saving state machine (`ZeroFpsController`).
//!
//! Enforces the ZeroBound 0fps contract:
//! - Transitions `ActiveStreaming` -> `CooldownCheck` -> `Idle0Fps` only after
//!   BOTH `>= IDLE_0FPS_THRESHOLD_MS` (180 ms) AND `>= IDLE_0FPS_MIN_FRAMES` (3)
//!   consecutive static frames with zero cursor/input activity.
//! - Wakes instantaneously (`< 0.5 ms`, single state transition without encoder
//!   recreation) back to `ActiveStreaming` on any dirty rect, cursor change, or
//!   remote input activity.
//! - Emits periodic `DPB_KEEPALIVE_INTERVAL_MS` (5000 ms) Skip/P-frame refreshes
//!   and `IDLE_HEARTBEAT_INTERVAL_MS` (200 ms) telemetry ticks during silence.
//! - NEVER destroys or tears down the hardware encoder handle on idle transitions.

use crate::contract::{
    DPB_KEEPALIVE_INTERVAL_MS, IDLE_0FPS_MIN_FRAMES, IDLE_0FPS_THRESHOLD_MS,
    IDLE_HEARTBEAT_INTERVAL_MS, ZeroFpsState,
};
use std::time::Duration;

/// Tunable thresholds for [`ZeroFpsController`], defaulting to the locked contract constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZeroFpsConfig {
    pub idle_threshold_ms: u64,
    pub idle_min_frames: u32,
    pub dpb_keepalive_interval_ms: u64,
    pub idle_heartbeat_interval_ms: u64,
}

impl Default for ZeroFpsConfig {
    fn default() -> Self {
        Self {
            idle_threshold_ms: IDLE_0FPS_THRESHOLD_MS,
            idle_min_frames: IDLE_0FPS_MIN_FRAMES,
            dpb_keepalive_interval_ms: DPB_KEEPALIVE_INTERVAL_MS,
            idle_heartbeat_interval_ms: IDLE_HEARTBEAT_INTERVAL_MS,
        }
    }
}

/// Action the capture/encode loop must execute for the current tick or frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameEncodeAction {
    /// Submit the captured GPU frame to the live hardware encoder immediately.
    EncodeFrame,
    /// Suppress hardware encoding (0fps idle or static capture timeout).
    SkipEncode,
    /// Emit a single lightweight Skip/P-frame to keep the decoder DPB fresh
    /// after `DPB_KEEPALIVE_INTERVAL_MS` (5000 ms) of silence.
    EmitDpbKeepaliveFrame,
}

/// Complete decision emitted by [`ZeroFpsController`] on every event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZeroFpsDecision {
    pub state: ZeroFpsState,
    pub action: FrameEncodeAction,
    pub send_idle_heartbeat: bool,
    pub woke_from_idle: bool,
    /// Invariant: always `true`. The encoder handle must NEVER be destroyed when entering idle.
    pub keep_encoder_alive: bool,
}

/// Monotonic counters exposed for telemetry and verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ZeroFpsStats {
    pub total_idle_entries: u64,
    pub total_wakeups: u64,
    pub total_skipped_frames: u64,
    pub total_dpb_keepalives: u64,
    pub total_idle_heartbeats: u64,
}

/// Zero-allocation deterministic state machine governing 0fps static-frame suppression.
#[derive(Debug, Clone)]
pub struct ZeroFpsController {
    config: ZeroFpsConfig,
    state: ZeroFpsState,
    consecutive_static_frames: u32,
    last_activity_us: u64,
    cooldown_started_us: Option<u64>,
    idle_entered_us: Option<u64>,
    last_dpb_keepalive_us: u64,
    last_idle_heartbeat_us: u64,
    stats: ZeroFpsStats,
}

impl ZeroFpsController {
    pub fn new(start_time_us: u64) -> Self {
        Self::with_config(start_time_us, ZeroFpsConfig::default())
    }

    pub fn with_config(start_time_us: u64, config: ZeroFpsConfig) -> Self {
        Self {
            config,
            state: ZeroFpsState::ActiveStreaming,
            consecutive_static_frames: 0,
            last_activity_us: start_time_us,
            cooldown_started_us: None,
            idle_entered_us: None,
            last_dpb_keepalive_us: start_time_us,
            last_idle_heartbeat_us: start_time_us,
            stats: ZeroFpsStats::default(),
        }
    }

    pub const fn state(&self) -> ZeroFpsState {
        self.state
    }

    pub const fn is_idle(&self) -> bool {
        matches!(self.state, ZeroFpsState::Idle0Fps)
    }

    pub const fn consecutive_static_frames(&self) -> u32 {
        self.consecutive_static_frames
    }

    pub const fn config(&self) -> ZeroFpsConfig {
        self.config
    }

    pub const fn stats(&self) -> ZeroFpsStats {
        self.stats
    }

    pub const fn idle_entered_us(&self) -> Option<u64> {
        self.idle_entered_us
    }

    /// Processes a newly acquired frame with its dirty-rect and cursor-change flags.
    pub fn on_frame_observed(
        &mut self,
        now_us: u64,
        has_dirty_rects: bool,
        cursor_changed: bool,
    ) -> ZeroFpsDecision {
        if has_dirty_rects || cursor_changed {
            return self.wake_to_active(now_us, FrameEncodeAction::EncodeFrame);
        }

        self.consecutive_static_frames = self.consecutive_static_frames.saturating_add(1);

        match self.state {
            ZeroFpsState::ActiveStreaming => {
                self.state = ZeroFpsState::CooldownCheck;
                self.cooldown_started_us = Some(now_us);
                if self.should_enter_idle(now_us) {
                    self.enter_idle(now_us)
                } else {
                    ZeroFpsDecision {
                        state: self.state,
                        action: FrameEncodeAction::EncodeFrame,
                        send_idle_heartbeat: false,
                        woke_from_idle: false,
                        keep_encoder_alive: true,
                    }
                }
            }
            ZeroFpsState::CooldownCheck => {
                if self.should_enter_idle(now_us) {
                    self.enter_idle(now_us)
                } else {
                    ZeroFpsDecision {
                        state: self.state,
                        action: FrameEncodeAction::EncodeFrame,
                        send_idle_heartbeat: false,
                        woke_from_idle: false,
                        keep_encoder_alive: true,
                    }
                }
            }
            ZeroFpsState::Idle0Fps => self.evaluate_idle_tick(now_us),
        }
    }

    /// Processes a capture timeout (`MediaError::Timeout`) when the OS compositor
    /// delivered no frame update within the poll interval.
    pub fn on_capture_timeout(&mut self, now_us: u64) -> ZeroFpsDecision {
        self.consecutive_static_frames = self.consecutive_static_frames.saturating_add(1);

        match self.state {
            ZeroFpsState::ActiveStreaming => {
                self.state = ZeroFpsState::CooldownCheck;
                self.cooldown_started_us = Some(now_us);
                if self.should_enter_idle(now_us) {
                    self.enter_idle(now_us)
                } else {
                    self.stats.total_skipped_frames += 1;
                    ZeroFpsDecision {
                        state: self.state,
                        action: FrameEncodeAction::SkipEncode,
                        send_idle_heartbeat: false,
                        woke_from_idle: false,
                        keep_encoder_alive: true,
                    }
                }
            }
            ZeroFpsState::CooldownCheck => {
                if self.should_enter_idle(now_us) {
                    self.enter_idle(now_us)
                } else {
                    self.stats.total_skipped_frames += 1;
                    ZeroFpsDecision {
                        state: self.state,
                        action: FrameEncodeAction::SkipEncode,
                        send_idle_heartbeat: false,
                        woke_from_idle: false,
                        keep_encoder_alive: true,
                    }
                }
            }
            ZeroFpsState::Idle0Fps => self.evaluate_idle_tick(now_us),
        }
    }

    /// Instantaneous wakeup triggered by incoming remote keyboard/mouse/gamepad input
    /// or local cursor motion, ensuring `< 0.5 ms` responsiveness with the live encoder.
    pub fn on_input_activity(&mut self, now_us: u64) -> ZeroFpsDecision {
        self.wake_to_active(now_us, FrameEncodeAction::SkipEncode)
    }

    /// Recommended OS capture wait timeout: responsive during streaming/cooldown,
    /// power-saving (100 ms) during `Idle0Fps` (OS wakes immediately on new present).
    pub fn recommended_acquire_timeout(&self, target_fps: u32) -> Duration {
        match self.state {
            ZeroFpsState::Idle0Fps => Duration::from_millis(100),
            ZeroFpsState::ActiveStreaming | ZeroFpsState::CooldownCheck => {
                let fps = target_fps.clamp(15, 240);
                // ~1.2x frame interval, bounded cleanly to [4 ms, 20 ms].
                let ms = (1200 / u64::from(fps)).clamp(4, 20);
                Duration::from_millis(ms)
            }
        }
    }

    #[inline]
    fn should_enter_idle(&self, now_us: u64) -> bool {
        let elapsed_us = now_us.saturating_sub(self.last_activity_us);
        let threshold_us = self.config.idle_threshold_ms.saturating_mul(1000);
        self.consecutive_static_frames >= self.config.idle_min_frames && elapsed_us >= threshold_us
    }

    fn enter_idle(&mut self, now_us: u64) -> ZeroFpsDecision {
        self.state = ZeroFpsState::Idle0Fps;
        self.idle_entered_us = Some(now_us);
        self.last_dpb_keepalive_us = now_us;
        self.last_idle_heartbeat_us = now_us;
        self.stats.total_idle_entries += 1;
        self.stats.total_skipped_frames += 1;

        ZeroFpsDecision {
            state: ZeroFpsState::Idle0Fps,
            action: FrameEncodeAction::SkipEncode,
            send_idle_heartbeat: false,
            woke_from_idle: false,
            keep_encoder_alive: true,
        }
    }

    fn wake_to_active(&mut self, now_us: u64, action: FrameEncodeAction) -> ZeroFpsDecision {
        let woke_from_idle = self.state == ZeroFpsState::Idle0Fps;
        self.state = ZeroFpsState::ActiveStreaming;
        self.consecutive_static_frames = 0;
        self.last_activity_us = now_us;
        self.cooldown_started_us = None;
        self.idle_entered_us = None;
        self.last_dpb_keepalive_us = now_us;
        self.last_idle_heartbeat_us = now_us;
        if woke_from_idle {
            self.stats.total_wakeups += 1;
        }

        ZeroFpsDecision {
            state: ZeroFpsState::ActiveStreaming,
            action,
            send_idle_heartbeat: false,
            woke_from_idle,
            keep_encoder_alive: true,
        }
    }

    fn evaluate_idle_tick(&mut self, now_us: u64) -> ZeroFpsDecision {
        let keepalive_interval_us = self.config.dpb_keepalive_interval_ms.saturating_mul(1000);
        let heartbeat_interval_us = self.config.idle_heartbeat_interval_ms.saturating_mul(1000);

        let action = if keepalive_interval_us > 0
            && now_us.saturating_sub(self.last_dpb_keepalive_us) >= keepalive_interval_us
        {
            self.last_dpb_keepalive_us = now_us;
            self.stats.total_dpb_keepalives += 1;
            FrameEncodeAction::EmitDpbKeepaliveFrame
        } else {
            self.stats.total_skipped_frames += 1;
            FrameEncodeAction::SkipEncode
        };

        let send_idle_heartbeat = if heartbeat_interval_us > 0
            && now_us.saturating_sub(self.last_idle_heartbeat_us) >= heartbeat_interval_us
        {
            self.last_idle_heartbeat_us = now_us;
            self.stats.total_idle_heartbeats += 1;
            true
        } else {
            false
        };

        ZeroFpsDecision {
            state: ZeroFpsState::Idle0Fps,
            action,
            send_idle_heartbeat,
            woke_from_idle: false,
            keep_encoder_alive: true,
        }
    }
}
