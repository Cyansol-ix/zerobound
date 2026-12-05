//! RAII GPU surface lease (`OwnedSurfaceLease`) and cross-platform zero-copy
//! `PlatformScreenCapturer` bindings matching `zb_native_macos.h` and `zb_native_win.h`.
//!
//! Native `extern "C"` symbol imports are feature-gated behind `mac-sck` and
//! `win-dxgi` so default workspace builds succeed without linking native static
//! libraries yet. Unsupported OS/feature combinations cleanly return
//! `MediaError::UnsupportedPlatform` and NEVER fall back to CPU pixel copies.

use crate::contract::{
    CapturedFrame, CursorShapeUpdate, MediaError, NativeFrameHandle, ScreenCapturer, SurfaceLease,
};
use crate::imp::dirty_rect::DirtyRectTracker;
use std::ffi::c_void;
use std::sync::Mutex;
use std::time::Duration;
use zb_proto::{ColorSpace, PixelFormat};

#[cfg(any(
    all(target_os = "macos", feature = "mac-sck"),
    all(target_os = "windows", feature = "win-dxgi")
))]
use std::sync::Arc;

#[cfg(any(
    all(target_os = "macos", feature = "mac-sck"),
    all(target_os = "windows", feature = "win-dxgi")
))]
use zb_proto::{DirtyRect, FrameTimestamp};

/// C ABI declarations matching `native/macos/include/zb_native_macos.h` and
/// `native/windows/include/zb_native_win.h`.
pub mod ffi {
    use std::ffi::c_void;

    pub const ZB_MAC_OK: i32 = 0;
    pub const ZB_MAC_ERR_INVALID_ARG: i32 = -1;
    pub const ZB_MAC_ERR_TCC_DENIED: i32 = -2;
    pub const ZB_MAC_ERR_TIMEOUT: i32 = -3;
    pub const ZB_MAC_ERR_DISPLAY_LOST: i32 = -4;
    pub const ZB_MAC_ERR_ENCODER_UNAVAILABLE: i32 = -5;
    pub const ZB_MAC_ERR_DECODER_UNAVAILABLE: i32 = -6;
    pub const ZB_MAC_ERR_OUT_OF_MEMORY: i32 = -7;
    pub const ZB_MAC_ERR_UNSUPPORTED: i32 = -8;
    pub const ZB_MAC_ERR_INTERNAL: i32 = -9;

    pub const ZB_WIN_OK: i32 = 0;
    pub const ZB_WIN_ERR_INVALID_ARG: i32 = -1;
    pub const ZB_WIN_ERR_DEVICE_LOST: i32 = -2;
    pub const ZB_WIN_ERR_ACCESS_LOST: i32 = -3;
    pub const ZB_WIN_ERR_TIMEOUT: i32 = -4;
    pub const ZB_WIN_ERR_ENCODER_UNAVAILABLE: i32 = -5;
    pub const ZB_WIN_ERR_DECODER_UNAVAILABLE: i32 = -6;
    pub const ZB_WIN_ERR_OUT_OF_MEMORY: i32 = -7;
    pub const ZB_WIN_ERR_DRIVER_MISSING: i32 = -8;
    pub const ZB_WIN_ERR_UNSUPPORTED: i32 = -9;
    pub const ZB_WIN_ERR_INTERNAL: i32 = -10;

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct ZbMacDirtyRect {
        pub x: i32,
        pub y: i32,
        pub width: i32,
        pub height: i32,
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub struct ZbMacCapturedFrame {
        pub cv_pixel_buffer: *mut c_void,
        pub io_surface: *mut c_void,
        pub width: u32,
        pub height: u32,
        pub pixel_format: u8,
        pub color_space: u8,
        pub is_hdr: u8,
        pub cursor_included: u8,
        pub capture_start_us: u64,
        pub capture_done_us: u64,
        pub frame_seq: u64,
        pub dirty_rect_count: u32,
        pub dirty_rects: [ZbMacDirtyRect; 8],
    }

    impl Default for ZbMacCapturedFrame {
        fn default() -> Self {
            Self {
                cv_pixel_buffer: core::ptr::null_mut(),
                io_surface: core::ptr::null_mut(),
                width: 0,
                height: 0,
                pixel_format: 0,
                color_space: 0,
                is_hdr: 0,
                cursor_included: 0,
                capture_start_us: 0,
                capture_done_us: 0,
                frame_seq: 0,
                dirty_rect_count: 0,
                dirty_rects: [ZbMacDirtyRect::default(); 8],
            }
        }
    }

    // SAFETY: `ZbMacCapturedFrame` carries CoreVideo/IOSurface pointers retained
    // by the native macOS layer and synchronized across capture/encode threads.
    unsafe impl Send for ZbMacCapturedFrame {}
    // SAFETY: Read-only frame descriptor once returned from `zb_mac_sck_acquire_frame`.
    unsafe impl Sync for ZbMacCapturedFrame {}

    pub type ZbMacAudioPcmCallback = Option<
        unsafe extern "C" fn(
            user_ctx: *mut c_void,
            interleaved_pcm: *const f32,
            frame_count: usize,
            capture_ts_us: u64,
        ),
    >;

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct ZbWinRect {
        pub x: i32,
        pub y: i32,
        pub width: i32,
        pub height: i32,
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub struct ZbWinCapturedFrame {
        pub d3d11_texture: *mut c_void,
        pub shared_nt_handle: *mut c_void,
        pub subresource_index: u32,
        pub keyed_mutex_key: u64,
        pub adapter_luid: u64,
        pub width: u32,
        pub height: u32,
        pub pixel_format: u8,
        pub color_space: u8,
        pub is_hdr: u8,
        pub cursor_included: u8,
        pub capture_start_us: u64,
        pub capture_done_us: u64,
        pub frame_seq: u64,
        pub dirty_rect_count: u32,
        pub dirty_rects: [ZbWinRect; 8],
    }

    impl Default for ZbWinCapturedFrame {
        fn default() -> Self {
            Self {
                d3d11_texture: core::ptr::null_mut(),
                shared_nt_handle: core::ptr::null_mut(),
                subresource_index: 0,
                keyed_mutex_key: 0,
                adapter_luid: 0,
                width: 0,
                height: 0,
                pixel_format: 0,
                color_space: 0,
                is_hdr: 0,
                cursor_included: 0,
                capture_start_us: 0,
                capture_done_us: 0,
                frame_seq: 0,
                dirty_rect_count: 0,
                dirty_rects: [ZbWinRect::default(); 8],
            }
        }
    }

    // SAFETY: `ZbWinCapturedFrame` carries AddRef'd D3D11 texture / NT handle pointers
    // guarded by driver fences/keyed mutexes across capture/encode threads.
    unsafe impl Send for ZbWinCapturedFrame {}
    // SAFETY: Read-only frame descriptor once returned from `zb_win_capture_acquire`.
    unsafe impl Sync for ZbWinCapturedFrame {}

    #[cfg(all(target_os = "macos", feature = "mac-sck"))]
    extern "C" {
        pub fn zb_mac_sck_create(
            display_id: u32,
            target_fps: u32,
            capture_audio: bool,
            audio_cb: ZbMacAudioPcmCallback,
            audio_ctx: *mut c_void,
            out_handle: *mut *mut c_void,
        ) -> i32;
        pub fn zb_mac_sck_acquire_frame(
            handle: *mut c_void,
            timeout_ms: u32,
            out_frame: *mut ZbMacCapturedFrame,
        ) -> i32;
        pub fn zb_mac_sck_release_frame(handle: *mut c_void, frame: *const ZbMacCapturedFrame);
        pub fn zb_mac_sck_destroy(handle: *mut c_void);
    }

    #[cfg(all(target_os = "windows", feature = "win-dxgi"))]
    extern "C" {
        pub fn zb_win_capture_create(
            display_id: u32,
            target_fps: u32,
            out_handle: *mut *mut c_void,
        ) -> i32;
        pub fn zb_win_capture_acquire(
            handle: *mut c_void,
            timeout_ms: u32,
            out_frame: *mut ZbWinCapturedFrame,
        ) -> i32;
        pub fn zb_win_capture_release_frame(handle: *mut c_void, frame: *const ZbWinCapturedFrame);
        pub fn zb_win_capture_destroy(handle: *mut c_void);
    }
}

/// Converts a raw ABI pixel-format discriminant into [`PixelFormat`].
pub const fn pixel_format_from_u8(raw: u8) -> PixelFormat {
    match raw {
        0 => PixelFormat::Bgra8Unorm,
        1 => PixelFormat::Rgba8Unorm,
        2 => PixelFormat::Nv12,
        3 => PixelFormat::P010,
        4 => PixelFormat::Rgb10A2,
        5 => PixelFormat::Yuv444,
        _ => PixelFormat::Bgra8Unorm,
    }
}

/// Converts a raw ABI color-space discriminant into [`ColorSpace`].
pub const fn color_space_from_u8(raw: u8) -> ColorSpace {
    match raw {
        0 => ColorSpace::Bt709Limited,
        1 => ColorSpace::Bt709Full,
        2 => ColorSpace::Bt2020PqHdr,
        _ => ColorSpace::Bt709Limited,
    }
}

/// Maps `ZbMacStatus` integer codes from `zb_native_macos.h` into [`MediaError`].
pub fn mac_status_to_result(code: i32) -> Result<(), MediaError> {
    match code {
        ffi::ZB_MAC_OK => Ok(()),
        ffi::ZB_MAC_ERR_TIMEOUT => Err(MediaError::Timeout),
        ffi::ZB_MAC_ERR_TCC_DENIED => Err(MediaError::DesktopAccessLost),
        ffi::ZB_MAC_ERR_DISPLAY_LOST => Err(MediaError::DeviceLost(code as u32)),
        ffi::ZB_MAC_ERR_ENCODER_UNAVAILABLE => {
            Err(MediaError::EncoderInitFailed("macOS VideoToolbox unavailable".into()))
        }
        ffi::ZB_MAC_ERR_DECODER_UNAVAILABLE => {
            Err(MediaError::DecoderInitFailed("macOS VideoToolbox decoder unavailable".into()))
        }
        ffi::ZB_MAC_ERR_UNSUPPORTED => Err(MediaError::UnsupportedPlatform),
        other => Err(MediaError::Platform {
            code: other,
            msg: format!("zb_mac status error ({other})"),
        }),
    }
}

/// Maps `ZbWinStatus` integer codes from `zb_native_win.h` into [`MediaError`].
pub fn win_status_to_result(code: i32) -> Result<(), MediaError> {
    match code {
        ffi::ZB_WIN_OK => Ok(()),
        ffi::ZB_WIN_ERR_DEVICE_LOST => Err(MediaError::DeviceLost(code as u32)),
        ffi::ZB_WIN_ERR_ACCESS_LOST => Err(MediaError::DesktopAccessLost),
        ffi::ZB_WIN_ERR_TIMEOUT => Err(MediaError::Timeout),
        ffi::ZB_WIN_ERR_ENCODER_UNAVAILABLE => {
            Err(MediaError::EncoderInitFailed("Windows hardware encoder unavailable".into()))
        }
        ffi::ZB_WIN_ERR_DECODER_UNAVAILABLE => {
            Err(MediaError::DecoderInitFailed("Windows hardware decoder unavailable".into()))
        }
        ffi::ZB_WIN_ERR_UNSUPPORTED => Err(MediaError::UnsupportedPlatform),
        other => Err(MediaError::Platform {
            code: other,
            msg: format!("zb_win status error ({other})"),
        }),
    }
}

/// Clones a raw [`NativeFrameHandle`] descriptor without touching underlying pixels.
pub fn clone_native_frame_handle(handle: &NativeFrameHandle) -> NativeFrameHandle {
    match *handle {
        #[cfg(target_os = "windows")]
        NativeFrameHandle::WinD3D11 {
            texture_ptr,
            shared_nt_handle,
            adapter_luid,
            subresource_idx,
            keyed_mutex_key,
        } => NativeFrameHandle::WinD3D11 {
            texture_ptr,
            shared_nt_handle,
            adapter_luid,
            subresource_idx,
            keyed_mutex_key,
        },
        #[cfg(target_os = "macos")]
        NativeFrameHandle::MacIOSurface {
            cv_pixel_buffer,
            io_surface,
        } => NativeFrameHandle::MacIOSurface {
            cv_pixel_buffer,
            io_surface,
        },
        #[cfg(target_os = "android")]
        NativeFrameHandle::AndroidSurface {
            hardware_buffer,
            codec_buffer_idx,
            render_immediately,
        } => NativeFrameHandle::AndroidSurface {
            hardware_buffer,
            codec_buffer_idx,
            render_immediately,
        },
        NativeFrameHandle::CpuFallback {
            data,
            stride,
            byte_len,
        } => NativeFrameHandle::CpuFallback {
            data,
            stride,
            byte_len,
        },
    }
}

#[cfg(all(target_os = "macos", feature = "mac-sck"))]
struct MacCaptureGuard {
    handle: *mut c_void,
}

#[cfg(all(target_os = "macos", feature = "mac-sck"))]
// SAFETY: `zb_mac_sck_*` native handle is internally synchronized and only destroyed
// when the final `Arc<MacCaptureGuard>` drops after all in-flight frame leases complete.
unsafe impl Send for MacCaptureGuard {}
#[cfg(all(target_os = "macos", feature = "mac-sck"))]
// SAFETY: Native `zb_mac_sck_release_frame` is safe to call from any thread while
// the capture handle remains alive via `Arc<MacCaptureGuard>`.
unsafe impl Sync for MacCaptureGuard {}

#[cfg(all(target_os = "macos", feature = "mac-sck"))]
impl Drop for MacCaptureGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was created by `zb_mac_sck_create` and this
            // `Drop` runs exactly once when the last `Arc<MacCaptureGuard>` drops.
            unsafe {
                ffi::zb_mac_sck_destroy(self.handle);
            }
            self.handle = core::ptr::null_mut();
        }
    }
}

#[cfg(all(target_os = "windows", feature = "win-dxgi"))]
struct WinCaptureGuard {
    handle: *mut c_void,
}

#[cfg(all(target_os = "windows", feature = "win-dxgi"))]
// SAFETY: `zb_win_capture_*` native handle is synchronized by DXGI/D3D11 multithread
// protection and destroyed only when the final `Arc<WinCaptureGuard>` drops.
unsafe impl Send for WinCaptureGuard {}
#[cfg(all(target_os = "windows", feature = "win-dxgi"))]
// SAFETY: `zb_win_capture_release_frame` may execute from the encode thread while
// the capture guard keeps the underlying D3D11/DXGI device alive.
unsafe impl Sync for WinCaptureGuard {}

#[cfg(all(target_os = "windows", feature = "win-dxgi"))]
impl Drop for WinCaptureGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was created by `zb_win_capture_create` and this
            // `Drop` runs exactly once when the last `Arc<WinCaptureGuard>` drops.
            unsafe {
                ffi::zb_win_capture_destroy(self.handle);
            }
            self.handle = core::ptr::null_mut();
        }
    }
}

type ReleaseFn = Box<dyn FnOnce(&NativeFrameHandle) + Send + 'static>;

enum LeaseReleaser {
    #[cfg(all(target_os = "macos", feature = "mac-sck"))]
    MacSck {
        guard: Arc<MacCaptureGuard>,
        raw: ffi::ZbMacCapturedFrame,
    },
    #[cfg(all(target_os = "windows", feature = "win-dxgi"))]
    WinDxgi {
        guard: Arc<WinCaptureGuard>,
        raw: ffi::ZbWinCapturedFrame,
    },
    Custom(Mutex<Option<ReleaseFn>>),
}

/// RAII lease guarding an acquired native GPU surface (`IOSurfaceRef` / `ID3D11Texture2D`).
///
/// Guarantees that the native release callback runs **at most once** when the final
/// `Arc<OwnedSurfaceLease>` drops, preventing DWM/ScreenCaptureKit stalls and leaks.
pub struct OwnedSurfaceLease {
    handle: NativeFrameHandle,
    releaser: LeaseReleaser,
}

impl OwnedSurfaceLease {
    /// Creates an RAII surface lease backed by a custom release callback.
    pub fn with_releaser<F>(handle: NativeFrameHandle, on_release: F) -> Self
    where
        F: FnOnce(&NativeFrameHandle) + Send + 'static,
    {
        Self {
            handle,
            releaser: LeaseReleaser::Custom(Mutex::new(Some(Box::new(on_release)))),
        }
    }

    #[cfg(all(target_os = "macos", feature = "mac-sck"))]
    fn from_mac_sck(guard: Arc<MacCaptureGuard>, raw: ffi::ZbMacCapturedFrame) -> Self {
        let handle = NativeFrameHandle::MacIOSurface {
            cv_pixel_buffer: raw.cv_pixel_buffer,
            io_surface: raw.io_surface,
        };
        Self {
            handle,
            releaser: LeaseReleaser::MacSck { guard, raw },
        }
    }

    #[cfg(all(target_os = "windows", feature = "win-dxgi"))]
    fn from_win_dxgi(guard: Arc<WinCaptureGuard>, raw: ffi::ZbWinCapturedFrame) -> Self {
        let handle = NativeFrameHandle::WinD3D11 {
            texture_ptr: raw.d3d11_texture,
            shared_nt_handle: raw.shared_nt_handle,
            adapter_luid: raw.adapter_luid,
            subresource_idx: raw.subresource_index,
            keyed_mutex_key: raw.keyed_mutex_key,
        };
        Self {
            handle,
            releaser: LeaseReleaser::WinDxgi { guard, raw },
        }
    }
}

impl SurfaceLease for OwnedSurfaceLease {
    fn clone_handle(&self) -> NativeFrameHandle {
        clone_native_frame_handle(&self.handle)
    }
}

impl Drop for OwnedSurfaceLease {
    fn drop(&mut self) {
        match &mut self.releaser {
            #[cfg(all(target_os = "macos", feature = "mac-sck"))]
            LeaseReleaser::MacSck { guard, raw } => {
                if !guard.handle.is_null() {
                    // SAFETY: `guard` holds an `Arc` keeping the SCK handle alive until
                    // this release call finishes; `raw` is the exact frame acquired from it.
                    unsafe {
                        ffi::zb_mac_sck_release_frame(guard.handle, raw as *const _);
                    }
                }
            }
            #[cfg(all(target_os = "windows", feature = "win-dxgi"))]
            LeaseReleaser::WinDxgi { guard, raw } => {
                if !guard.handle.is_null() {
                    // SAFETY: `guard` holds an `Arc` keeping the DXGI capturer alive until
                    // this release call finishes; `raw` is the exact frame acquired from it.
                    unsafe {
                        ffi::zb_win_capture_release_frame(guard.handle, raw as *const _);
                    }
                }
            }
            LeaseReleaser::Custom(slot) => {
                if let Ok(guard) = slot.get_mut() {
                    if let Some(cb) = guard.take() {
                        cb(&self.handle);
                    }
                }
            }
        }
    }
}

/// Which zero-copy capture backend is compiled into this binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackendKind {
    MacScreenCaptureKit,
    WinDxgiDuplication,
    Unsupported,
}

enum NativeBackendState {
    #[cfg(all(target_os = "macos", feature = "mac-sck"))]
    MacSck(Arc<MacCaptureGuard>),
    #[cfg(all(target_os = "windows", feature = "win-dxgi"))]
    WinDxgi(Arc<WinCaptureGuard>),
    Idle,
}

/// Platform zero-copy screen capturer implementing [`ScreenCapturer`].
///
/// Never uses CPU pixel copies as a primary capture path; returns
/// [`MediaError::UnsupportedPlatform`] when compiled without a matching native
/// backend feature (`mac-sck` / `win-dxgi`).
pub struct PlatformScreenCapturer {
    backend: NativeBackendState,
    dirty_tracker: DirtyRectTracker,
    width: u32,
    height: u32,
    target_fps: u32,
    display_id: u32,
    capture_audio: bool,
}

impl Default for PlatformScreenCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformScreenCapturer {
    pub fn new() -> Self {
        Self {
            backend: NativeBackendState::Idle,
            dirty_tracker: DirtyRectTracker::new(0, 0),
            width: 0,
            height: 0,
            target_fps: 60,
            display_id: 0,
            capture_audio: false,
        }
    }

    pub fn with_audio_capture(mut self, capture_audio: bool) -> Self {
        self.capture_audio = capture_audio;
        self
    }

    /// Reports the compiled native backend kind for this target/feature set.
    pub const fn compiled_backend() -> CaptureBackendKind {
        #[cfg(all(target_os = "macos", feature = "mac-sck"))]
        {
            CaptureBackendKind::MacScreenCaptureKit
        }
        #[cfg(all(target_os = "windows", feature = "win-dxgi"))]
        {
            CaptureBackendKind::WinDxgiDuplication
        }
        #[cfg(not(any(
            all(target_os = "macos", feature = "mac-sck"),
            all(target_os = "windows", feature = "win-dxgi")
        )))]
        {
            CaptureBackendKind::Unsupported
        }
    }

    pub const fn display_id(&self) -> u32 {
        self.display_id
    }

    pub const fn target_fps(&self) -> u32 {
        self.target_fps
    }
}

impl ScreenCapturer for PlatformScreenCapturer {
    fn start(&mut self, display_id: u32, target_fps: u32) -> Result<(), MediaError> {
        if target_fps == 0 || target_fps > 240 {
            return Err(MediaError::Platform {
                code: -1,
                msg: format!("invalid target_fps: {target_fps}"),
            });
        }

        self.stop();
        self.display_id = display_id;
        self.target_fps = target_fps;

        #[cfg(all(target_os = "macos", feature = "mac-sck"))]
        {
            let mut raw_handle: *mut c_void = core::ptr::null_mut();
            // SAFETY: `raw_handle` is a valid non-null stack out-pointer; `zb_mac_sck_create`
            // initializes it on `ZB_MAC_OK` and leaves ownership with `MacCaptureGuard`.
            let status = unsafe {
                ffi::zb_mac_sck_create(
                    display_id,
                    target_fps,
                    self.capture_audio,
                    None,
                    core::ptr::null_mut(),
                    &mut raw_handle,
                )
            };
            mac_status_to_result(status)?;
            if raw_handle.is_null() {
                return Err(MediaError::Platform {
                    code: ffi::ZB_MAC_ERR_INTERNAL,
                    msg: "zb_mac_sck_create succeeded with null handle".into(),
                });
            }
            self.backend = NativeBackendState::MacSck(Arc::new(MacCaptureGuard {
                handle: raw_handle,
            }));
            Ok(())
        }

        #[cfg(all(target_os = "windows", feature = "win-dxgi"))]
        {
            let mut raw_handle: *mut c_void = core::ptr::null_mut();
            // SAFETY: `raw_handle` is a valid non-null stack out-pointer; `zb_win_capture_create`
            // initializes it on `ZB_WIN_OK` and transfers ownership to `WinCaptureGuard`.
            let status = unsafe { ffi::zb_win_capture_create(display_id, target_fps, &mut raw_handle) };
            win_status_to_result(status)?;
            if raw_handle.is_null() {
                return Err(MediaError::Platform {
                    code: ffi::ZB_WIN_ERR_INTERNAL,
                    msg: "zb_win_capture_create succeeded with null handle".into(),
                });
            }
            self.backend = NativeBackendState::WinDxgi(Arc::new(WinCaptureGuard {
                handle: raw_handle,
            }));
            Ok(())
        }

        #[cfg(not(any(
            all(target_os = "macos", feature = "mac-sck"),
            all(target_os = "windows", feature = "win-dxgi")
        )))]
        {
            tracing::debug!(
                display_id,
                target_fps,
                capture_audio = self.capture_audio,
                "PlatformScreenCapturer compiled without native capture backend feature"
            );
            let _ = core::ptr::null_mut::<c_void>();
            Err(MediaError::UnsupportedPlatform)
        }
    }

    fn acquire_next_frame(&mut self, timeout: Duration) -> Result<CapturedFrame, MediaError> {
        let timeout_ms = timeout.as_millis().min(u128::from(u32::MAX)) as u32;

        match &self.backend {
            #[cfg(all(target_os = "macos", feature = "mac-sck"))]
            NativeBackendState::MacSck(guard) => {
                let mut raw = ffi::ZbMacCapturedFrame::default();
                // SAFETY: `guard.handle` is a live `zb_mac_sck` handle and `raw` is a
                // valid initialized `ZbMacCapturedFrame` out-pointer.
                let status = unsafe {
                    ffi::zb_mac_sck_acquire_frame(guard.handle, timeout_ms, &mut raw)
                };
                mac_status_to_result(status)?;

                if self.width != raw.width || self.height != raw.height {
                    self.width = raw.width;
                    self.height = raw.height;
                    self.dirty_tracker.resize(raw.width, raw.height);
                }

                self.dirty_tracker.clear();
                let count = (raw.dirty_rect_count as usize).min(raw.dirty_rects.len());
                for r in &raw.dirty_rects[..count] {
                    self.dirty_tracker.push_rect(DirtyRect {
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                    });
                }

                let lease = Arc::new(OwnedSurfaceLease::from_mac_sck(Arc::clone(guard), raw));
                let handle = lease.clone_handle();
                Ok(CapturedFrame {
                    handle,
                    lease: Some(lease),
                    width: raw.width,
                    height: raw.height,
                    format: pixel_format_from_u8(raw.pixel_format),
                    color_space: color_space_from_u8(raw.color_space),
                    is_hdr: raw.is_hdr != 0,
                    timestamp: FrameTimestamp {
                        capture_start_us: raw.capture_start_us,
                        capture_done_us: raw.capture_done_us,
                        encode_done_us: 0,
                        frame_seq: raw.frame_seq,
                    },
                    dirty_rects: self.dirty_tracker.take_rects(),
                    cursor_included: raw.cursor_included != 0,
                })
            }
            #[cfg(all(target_os = "windows", feature = "win-dxgi"))]
            NativeBackendState::WinDxgi(guard) => {
                let mut raw = ffi::ZbWinCapturedFrame::default();
                // SAFETY: `guard.handle` is a live `zb_win_capture` handle and `raw` is a
                // valid initialized `ZbWinCapturedFrame` out-pointer.
                let status = unsafe {
                    ffi::zb_win_capture_acquire(guard.handle, timeout_ms, &mut raw)
                };
                win_status_to_result(status)?;

                if self.width != raw.width || self.height != raw.height {
                    self.width = raw.width;
                    self.height = raw.height;
                    self.dirty_tracker.resize(raw.width, raw.height);
                }

                self.dirty_tracker.clear();
                let count = (raw.dirty_rect_count as usize).min(raw.dirty_rects.len());
                for r in &raw.dirty_rects[..count] {
                    self.dirty_tracker.push_rect(DirtyRect {
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                    });
                }

                let lease = Arc::new(OwnedSurfaceLease::from_win_dxgi(Arc::clone(guard), raw));
                let handle = lease.clone_handle();
                Ok(CapturedFrame {
                    handle,
                    lease: Some(lease),
                    width: raw.width,
                    height: raw.height,
                    format: pixel_format_from_u8(raw.pixel_format),
                    color_space: color_space_from_u8(raw.color_space),
                    is_hdr: raw.is_hdr != 0,
                    timestamp: FrameTimestamp {
                        capture_start_us: raw.capture_start_us,
                        capture_done_us: raw.capture_done_us,
                        encode_done_us: 0,
                        frame_seq: raw.frame_seq,
                    },
                    dirty_rects: self.dirty_tracker.take_rects(),
                    cursor_included: raw.cursor_included != 0,
                })
            }
            NativeBackendState::Idle => {
                let _ = timeout_ms;
                Err(MediaError::UnsupportedPlatform)
            }
        }
    }

    fn poll_cursor_shape(&mut self) -> Option<CursorShapeUpdate> {
        // Hardware cursor shape updates are streamed asynchronously over UDP 0x03
        // once the platform native cursor observer hooks are linked.
        None
    }

    fn current_resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn stop(&mut self) {
        self.backend = NativeBackendState::Idle;
        self.width = 0;
        self.height = 0;
        self.dirty_tracker.resize(0, 0);
    }
}

impl Drop for PlatformScreenCapturer {
    fn drop(&mut self) {
        self.stop();
    }
}
