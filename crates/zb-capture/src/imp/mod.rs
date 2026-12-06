//! `zb-capture` zero-copy pipeline scheduling implementation.

pub mod dirty_rect;
pub mod pacer;
pub mod platform;
pub mod zero_fps;

pub use dirty_rect::{DirtyRectSummary, DirtyRectTracker, MAX_TRACKED_DIRTY_RECTS, rect_area};
pub use pacer::{
    CaptureFramePacer, CaptureLatencyHistogram, CapturePacingDecision, CapturePacingStats,
    MAX_CAPTURE_REFRESH_HZ, RefreshRateTarget, T_CAP_BUCKET_UPPER_BOUNDS_US, T_CAP_BUDGET_4K_US,
    T_CAP_BUDGET_1080P_US, T_CAP_HISTOGRAM_BUCKETS,
};
pub use platform::{
    CaptureBackendKind, OwnedSurfaceLease, PlatformScreenCapturer, clone_native_frame_handle,
    color_space_from_u8, ffi, mac_status_to_result, pixel_format_from_u8, win_status_to_result,
};
pub use zero_fps::{
    FrameEncodeAction, ZeroFpsConfig, ZeroFpsController, ZeroFpsDecision, ZeroFpsStats,
};
