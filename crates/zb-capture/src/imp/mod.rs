//! `zb-capture` zero-copy pipeline scheduling implementation.

pub mod dirty_rect;
pub mod platform;
pub mod zero_fps;

pub use dirty_rect::{DirtyRectSummary, DirtyRectTracker, MAX_TRACKED_DIRTY_RECTS, rect_area};
pub use platform::{
    CaptureBackendKind, OwnedSurfaceLease, PlatformScreenCapturer, clone_native_frame_handle,
    color_space_from_u8, ffi, mac_status_to_result, pixel_format_from_u8, win_status_to_result,
};
pub use zero_fps::{
    FrameEncodeAction, ZeroFpsConfig, ZeroFpsController, ZeroFpsDecision, ZeroFpsStats,
};
