use smallvec::SmallVec;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "android"))]
use std::ffi::c_void;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use zb_proto::{ColorSpace, DirtyRect, FrameTimestamp, PixelFormat};

pub const IDLE_0FPS_THRESHOLD_MS: u64 = 180;
pub const IDLE_0FPS_MIN_FRAMES: u32 = 3;
pub const DPB_KEEPALIVE_INTERVAL_MS: u64 = 5000;
pub const IDLE_HEARTBEAT_INTERVAL_MS: u64 = 200;

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("GPU device removed or reset: {0:#x}")]
    DeviceLost(u32),
    #[error("desktop access lost (UAC or LockScreen)")]
    DesktopAccessLost,
    #[error("hardware encoder unavailable: {0}")]
    EncoderInitFailed(String),
    #[error("hardware decoder unavailable: {0}")]
    DecoderInitFailed(String),
    #[error("capture timeout (static frame)")]
    Timeout,
    #[error("unsupported platform operation")]
    UnsupportedPlatform,
    #[error("platform API error ({code}): {msg}")]
    Platform { code: i32, msg: String },
}

/// Cross-platform zero-copy GPU handle.
/// `CpuFallback` is strictly reserved for last-resort software encoding fallback.
#[derive(Debug)]
pub enum NativeFrameHandle {
    #[cfg(target_os = "windows")]
    WinD3D11 {
        texture_ptr: *mut c_void,
        shared_nt_handle: *mut c_void,
        adapter_luid: u64,
        subresource_idx: u32,
        keyed_mutex_key: u64,
    },
    #[cfg(target_os = "macos")]
    MacIOSurface {
        cv_pixel_buffer: *mut c_void,
        io_surface: *mut c_void,
    },
    #[cfg(target_os = "android")]
    AndroidSurface {
        hardware_buffer: *mut c_void,
        codec_buffer_idx: isize,
        render_immediately: bool,
    },
    CpuFallback {
        data: *const u8,
        stride: u32,
        byte_len: usize,
    },
}

// SAFETY: Underlying GPU/IOSurface/AHardwareBuffer handles are synchronized by
// OS driver fences/CFRetain/AddRef and passed across dedicated capture/encode threads.
unsafe impl Send for NativeFrameHandle {}
// SAFETY: Shared read-only handle descriptors with immutable backing textures.
unsafe impl Sync for NativeFrameHandle {}

pub trait SurfaceLease: Send + Sync {
    fn clone_handle(&self) -> NativeFrameHandle;
}

pub struct CapturedFrame {
    pub handle: NativeFrameHandle,
    pub lease: Option<Arc<dyn SurfaceLease>>,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub color_space: ColorSpace,
    pub is_hdr: bool,
    pub timestamp: FrameTimestamp,
    pub dirty_rects: SmallVec<[DirtyRect; 8]>,
    pub cursor_included: bool,
}

#[derive(Debug, Clone)]
pub struct CursorShapeUpdate {
    pub visible: bool,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub width: u16,
    pub height: u16,
    pub is_monochrome: bool,
    pub rgba_or_xor_bitmap: Vec<u8>,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZeroFpsState {
    ActiveStreaming = 0,
    CooldownCheck = 1,
    Idle0Fps = 2,
}

pub trait ScreenCapturer: Send {
    fn start(&mut self, display_id: u32, target_fps: u32) -> Result<(), MediaError>;
    fn acquire_next_frame(&mut self, timeout: Duration) -> Result<CapturedFrame, MediaError>;
    fn poll_cursor_shape(&mut self) -> Option<CursorShapeUpdate>;
    fn current_resolution(&self) -> (u32, u32);
    fn stop(&mut self);
}
