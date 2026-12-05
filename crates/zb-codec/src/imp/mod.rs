//! `zb-codec` zero-copy pipeline scheduling implementation.

pub mod backend_ladder;
pub mod config_guard;
pub mod decode_queue;
pub mod scheduler;

pub use backend_ladder::{
    ANDROID_ENCODER_LADDER, BackendLadder, MACOS_ENCODER_LADDER, OTHER_ENCODER_LADDER,
    TDR_INITIAL_BACKOFF_MS, TDR_MAX_BACKOFF_MS, TDR_MAX_CONSECUTIVE_RETRIES, TargetPlatform,
    TdrPhase, TdrRecoveryState, WINDOWS_ENCODER_LADDER,
};
pub use config_guard::{
    DEFAULT_GDR_CYCLE_FRAMES_LAN, DEFAULT_GDR_CYCLE_FRAMES_WAN, DEFAULT_SLICE_COUNT_4K,
    DEFAULT_SLICE_COUNT_1080P, GdrWaveProgress, GdrWaveStep, LimitedEncoderConfig,
    MAX_ENCODER_FPS, MAX_ENCODER_HEIGHT, MAX_ENCODER_WIDTH, MAX_SLICE_COUNT,
    MIN_GDR_PERIOD_FRAMES, SoftwareFallbackLimiter, ValidatedEncoderPlan,
    compute_vbv_buffer_bits, compute_wan_max_frame_bytes, default_low_latency_config,
    recommended_slice_count, validate_low_latency_config,
};
pub use decode_queue::{
    DecodeQueueStats, LatestFrameConsumer, LatestFrameProducer, LatestFrameQueue,
};
pub use scheduler::{
    DEFAULT_LTR_MARK_INTERVAL_FRAMES, EncodePipelineScheduler, LTR_SLOT_COUNT, LtrSlotState,
    LtrStateTracker, RecoveryAction, ScheduledFrameOutcome, SchedulerStats,
};
