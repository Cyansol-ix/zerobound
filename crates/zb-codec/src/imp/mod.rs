//! `zb-codec` zero-copy pipeline scheduling implementation.

pub mod backend_ladder;
pub mod config_guard;
pub mod decode_queue;
pub mod fallback_chain;
pub mod hdr_tonemap;
pub mod negotiation;
pub mod scheduler;
pub mod tdr_recovery;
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
pub use fallback_chain::{
    ANDROID_DECODE_HARDWARE_ORDER, ANDROID_ENCODE_FALLBACK_ORDER, BackendProbeAttempt,
    CpuFallbackCaps, FallbackRole, FallbackSelectionReport, MACOS_DECODE_HARDWARE_ORDER,
    MACOS_ENCODE_FALLBACK_ORDER, MultiVendorFallbackChain, WINDOWS_DECODE_HARDWARE_ORDER,
    WINDOWS_ENCODE_FALLBACK_ORDER, is_hardware_backend,
};
pub use hdr_tonemap::{
    BT2020_TO_BT709_MATRIX, DEFAULT_HDR_SOURCE_PEAK_NITS, DEFAULT_SDR_TARGET_PEAK_NITS,
    GpuToneMapUniforms, HdrPipelineDecision, HdrTonemapConfig, MAX_SDR_TARGET_PEAK_NITS,
    MIN_SDR_TARGET_PEAK_NITS, PQ_C1, PQ_C2, PQ_C3, PQ_M1, PQ_M2, PQ_PEAK_LUMINANCE_NITS,
    ToneMapOperator, bt2020_to_bt709_linear, linear_to_bt709_oetf, pq_eotf_nits, pq_oetf_from_nits,
    tonemap_aces_filmic_scalar, tonemap_hdr10_pq_rgb_to_sdr_bt709, tonemap_reinhard_scalar,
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
pub use tdr_recovery::{
    FULL_RECOVERY_STAGES, HRESULT_DXGI_ERROR_DEVICE_HUNG, HRESULT_DXGI_ERROR_DEVICE_REMOVED,
    HRESULT_DXGI_ERROR_DEVICE_RESET, HotResetPipelineHooks, RecoveryReport, RecoveryStage,
    RecoveryTrigger, TDR_CIRCUIT_COOLDOWN_US, TDR_RECOVERY_BUDGET_MS, TDR_RECOVERY_BUDGET_US,
    TDR_STORM_MAX_EVENTS, TDR_STORM_WINDOW_US, TdrCoordinatorStats, TdrRecoveryCoordinator,
};
pub use wan_profile::{
    LAN_AUDIO_JITTER_MAX_MS, LAN_AUDIO_JITTER_MIN_MS, MIN_WAN_UPLINK_CAP_KBPS,
    PairedAudioProfileDirective, WAN_AUDIO_JITTER_MAX_CEIL_MS, WAN_AUDIO_JITTER_MIN_FLOOR_MS,
    WAN_AUDIO_LOSS_FLOOR_PERMILLE, WanAvCoordinator, WanTransitionSummary,
};
