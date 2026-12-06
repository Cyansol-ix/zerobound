//! `zb-codec` zero-copy pipeline scheduling implementation.

pub mod backend_ladder;
pub mod config_guard;
pub mod decode_queue;
pub mod negotiation;
pub mod scheduler;
pub mod wan_profile;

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
pub use negotiation::{
    AV1_REALTIME_MAX_ENCODE_US, CODEC_NEGOTIATION_PRIORITY, CodecNegotiator, HighRefreshPreset,
    MediaNegotiationRequest, NegotiatedMediaPlan, OFFICE_TEXT_420_FALLBACK_MAX_QP,
    OFFICE_TEXT_444_MAX_QP, OFFICE_TEXT_MIN_QP, PeerMediaCapabilities, Yuv444NegotiationOutcome,
};
pub use scheduler::{
    DEFAULT_LTR_MARK_INTERVAL_FRAMES, EncodePipelineScheduler, LTR_SLOT_COUNT, LtrSlotState,
    LtrStateTracker, RecoveryAction, ScheduledFrameOutcome, SchedulerStats,
};
pub use wan_profile::{
    LAN_AUDIO_JITTER_MAX_MS, LAN_AUDIO_JITTER_MIN_MS, MIN_WAN_UPLINK_CAP_KBPS,
    PairedAudioProfileDirective, WAN_AUDIO_JITTER_MAX_CEIL_MS, WAN_AUDIO_JITTER_MIN_FLOOR_MS,
    WAN_AUDIO_LOSS_FLOOR_PERMILLE, WanAvCoordinator, WanTransitionSummary,
};
