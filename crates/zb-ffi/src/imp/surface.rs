//! Zero-copy native rendering surface handle binding & strict `Depth <= 1` presentation queue.
//!
//! Enforces ZeroBound's Zero-Copy law:
//! - Only raw native rendering surface pointers (`HWND` / `IDCompositionVisual*`,
//!   `CAMetalLayer*`, `ANativeWindow*`) are bound atomically.
//! - Zero CPU pixel readback and zero `FlutterTexture` / `AndroidView` pixel copies.
//! - Uses `zb_codec::LatestFrameQueue` (`capacity == 1`, drop-oldest/keep-newest) so
//!   decode-to-present queue depth never exceeds `MAX_DECODE_TO_PRESENT_QUEUE_DEPTH (1)`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use zb_codec::{
    DecodeQueueStats, LatestFrameConsumer, LatestFrameProducer, LatestFrameQueue,
    MAX_DECODE_TO_PRESENT_QUEUE_DEPTH,
};
use zb_proto::{ColorSpace, FrameTimestamp, PixelFormat, VideoCodecType};

use crate::contract::FfiError;

/// Identifies the platform-native zero-copy swapchain / compositor surface kind.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeSurfaceKind {
    /// Windows `HWND` or `IDCompositionVisual*` bound to `IDXGISwapChain3` (Waitable + Tearing).
    WindowsDComp = 1,
    /// macOS `CAMetalLayer*` bound to `CVMetalTextureCache` zero-copy `IOSurfaceRef` planes.
    MacOsMetalLayer = 2,
    /// Android `ANativeWindow*` from bottom `SurfaceView` bound to `AMediaCodec` HWC overlay.
    AndroidNativeWindow = 3,
    /// Generic native opaque surface handle (cross-platform test/host target).
    GenericNative = 4,
}

impl NativeSurfaceKind {
    /// Returns the default native surface kind for the current target OS.
    pub const fn current_platform() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::WindowsDComp
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOsMetalLayer
        }
        #[cfg(target_os = "android")]
        {
            Self::AndroidNativeWindow
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "android")))]
        {
            Self::GenericNative
        }
    }
}

/// Lightweight metadata descriptor for a hardware-decoded video frame ready for zero-copy present.
///
/// Strictly contains zero pixel buffers: only GPU handle metadata, dimensions, color space,
/// and timing information for the native swapchain presenter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZeroCopyFrameDescriptor {
    pub frame_id: u32,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodecType,
    pub pixel_format: PixelFormat,
    pub color_space: ColorSpace,
    pub timestamp: FrameTimestamp,
    pub slice_count: u8,
    pub is_idr: bool,
    pub payload_bytes: u32,
}

/// Snapshot of the current atomic surface binding state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceBindingSnapshot {
    pub handle_addr: usize,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub kind: NativeSurfaceKind,
    pub presented_frames: u64,
    pub dropped_unattached_frames: u64,
}

impl SurfaceBindingSnapshot {
    /// Returns `true` when a non-null native surface handle is currently bound.
    #[inline]
    pub const fn is_attached(&self) -> bool {
        self.handle_addr != 0
    }
}

/// Lock-free atomic binding between a client session and its platform-native rendering surface.
///
/// Storing the pointer address in an `AtomicUsize` enables wait-free reads from the decode/present
/// hot path and atomic hot-swap/detach from UI lifecycle callbacks without any mutex contention.
pub struct SurfaceHandleBinding {
    handle_addr: AtomicUsize,
    generation: AtomicU64,
    width: AtomicU32,
    height: AtomicU32,
    presented_frames: AtomicU64,
    dropped_unattached_frames: AtomicU64,
    kind: NativeSurfaceKind,
}

impl SurfaceHandleBinding {
    /// Creates an unbound native surface slot initialized with target stream dimensions.
    pub const fn new(width: u32, height: u32) -> Self {
        Self {
            handle_addr: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            width: AtomicU32::new(width),
            height: AtomicU32::new(height),
            presented_frames: AtomicU64::new(0),
            dropped_unattached_frames: AtomicU64::new(0),
            kind: NativeSurfaceKind::current_platform(),
        }
    }

    /// Atomically binds or hot-replaces the native rendering surface handle.
    ///
    /// Rejects null pointers with `Err(FfiError::InvalidSurfaceHandle)`.
    /// Returns the monotonically increasing surface binding generation on success.
    pub fn attach(&self, native_handle: *mut c_void) -> Result<u64, FfiError> {
        if native_handle.is_null() {
            return Err(FfiError::InvalidSurfaceHandle);
        }
        let addr = native_handle as usize;
        self.handle_addr.store(addr, Ordering::Release);
        let gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(gen)
    }

    /// Atomically binds a native surface handle given as a raw address (e.g. from FRB v2).
    pub fn attach_addr(&self, native_handle_addr: usize) -> Result<u64, FfiError> {
        if native_handle_addr == 0 {
            return Err(FfiError::InvalidSurfaceHandle);
        }
        self.handle_addr
            .store(native_handle_addr, Ordering::Release);
        let gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(gen)
    }

    /// Atomically detaches the native surface handle, returning the previous address if bound.
    pub fn detach(&self) -> Option<usize> {
        let prev = self.handle_addr.swap(0, Ordering::AcqRel);
        if prev != 0 {
            self.generation.fetch_add(1, Ordering::AcqRel);
            Some(prev)
        } else {
            None
        }
    }

    /// Updates the logical target viewport dimensions (e.g. on window resize or rotation).
    pub fn update_dimensions(&self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.width.store(width, Ordering::Release);
            self.height.store(height, Ordering::Release);
        }
    }

    /// Returns the currently bound raw pointer, or `None` if detached.
    #[inline]
    pub fn current_handle(&self) -> Option<*mut c_void> {
        let addr = self.handle_addr.load(Ordering::Acquire);
        if addr == 0 {
            None
        } else {
            Some(addr as *mut c_void)
        }
    }

    /// Returns the currently bound address (`0` when detached).
    #[inline]
    pub fn current_addr(&self) -> usize {
        self.handle_addr.load(Ordering::Acquire)
    }

    /// Returns `true` if a non-null native surface handle is bound.
    #[inline]
    pub fn is_attached(&self) -> bool {
        self.handle_addr.load(Ordering::Acquire) != 0
    }

    /// Returns the current binding generation counter.
    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Records a zero-copy presentation attempt for a decoded frame.
    ///
    /// Returns `true` if a valid surface was attached and presentation succeeded;
    /// returns `false` if detached (incrementing `dropped_unattached_frames`).
    #[inline]
    pub fn record_present_attempt(&self) -> bool {
        if self.handle_addr.load(Ordering::Acquire) != 0 {
            self.presented_frames.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            self.dropped_unattached_frames
                .fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    /// Captures a consistent snapshot of the surface binding state.
    pub fn snapshot(&self) -> SurfaceBindingSnapshot {
        SurfaceBindingSnapshot {
            handle_addr: self.handle_addr.load(Ordering::Acquire),
            generation: self.generation.load(Ordering::Acquire),
            width: self.width.load(Ordering::Acquire),
            height: self.height.load(Ordering::Acquire),
            kind: self.kind,
            presented_frames: self.presented_frames.load(Ordering::Relaxed),
            dropped_unattached_frames: self.dropped_unattached_frames.load(Ordering::Relaxed),
        }
    }
}

/// Pair of `LatestFrameQueue` handles enforcing `MAX_DECODE_TO_PRESENT_QUEUE_DEPTH == 1`.
pub struct ZeroCopyPresentPipeline {
    binding: Arc<SurfaceHandleBinding>,
    producer: LatestFrameProducer<ZeroCopyFrameDescriptor>,
    consumer: LatestFrameConsumer<ZeroCopyFrameDescriptor>,
}

impl ZeroCopyPresentPipeline {
    /// Creates a new zero-copy decode-to-present queue bound to `binding`.
    pub fn new(binding: Arc<SurfaceHandleBinding>) -> Self {
        let queue = LatestFrameQueue::<ZeroCopyFrameDescriptor>::new();
        debug_assert_eq!(queue.capacity(), MAX_DECODE_TO_PRESENT_QUEUE_DEPTH);
        let (producer, consumer) = queue.split();
        Self {
            binding,
            producer,
            consumer,
        }
    }

    /// Enqueues the latest decoded frame descriptor.
    ///
    /// If a previous frame was still pending presentation, it is immediately dropped
    /// (drop-oldest / keep-newest) so latency never accumulates beyond 1 frame.
    /// Returns `true` if an older pending frame was evicted.
    #[inline]
    pub fn submit_decoded_frame(&mut self, desc: ZeroCopyFrameDescriptor) -> bool {
        self.producer.push(desc)
    }

    /// Pops the latest decoded frame and submits it to the bound native surface if attached.
    #[inline]
    pub fn present_latest(&mut self) -> Option<(ZeroCopyFrameDescriptor, bool)> {
        let frame = self.consumer.pop()?;
        let presented = self.binding.record_present_attempt();
        Some((frame, presented))
    }

    /// Returns queue depth & stale-frame eviction statistics.
    #[inline]
    pub fn queue_stats(&self) -> DecodeQueueStats {
        self.consumer.stats()
    }

    /// Returns the maximum allowed decode-to-present queue depth (always `1`).
    #[inline]
    pub const fn max_depth(&self) -> usize {
        MAX_DECODE_TO_PRESENT_QUEUE_DEPTH
    }
}
