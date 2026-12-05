use bytes::Bytes;
use std::ffi::c_void;
use zb_capture::{CapturedFrame, CursorShapeUpdate, MediaError, NativeFrameHandle};
use zb_proto::{
    ColorSpace, EncodingProfileMode, FrameTimestamp, HardwareBackend, PathProfile, PixelFormat,
    VideoCodecType,
};

pub const MAX_DECODE_TO_PRESENT_QUEUE_DEPTH: usize = 1;
pub const CPU_FALLBACK_MAX_WIDTH: u32 = 1920;
pub const CPU_FALLBACK_MAX_HEIGHT: u32 = 1080;
pub const CPU_FALLBACK_MAX_FPS: u32 = 30;
pub const CPU_FALLBACK_MAX_THREADS: u32 = 4;

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodecType,
    pub pixel_format: PixelFormat,
    pub path_profile: PathProfile,
    pub profile_mode: EncodingProfileMode,
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub slice_count: u16,
    pub intra_refresh_period_frames: u16,
    pub intra_refresh: bool,
    pub zero_reorder_delay: bool,
    pub enable_ltr: bool,
    pub enable_10bit: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub data: Bytes,
    pub is_keyframe: bool,
    pub codec: VideoCodecType,
    pub timestamp: FrameTimestamp,
    pub qp_avg: u8,
}

#[derive(Debug, Clone)]
pub struct EncodedSlicePacket {
    pub frame_id: u64,
    pub slice_index: u16,
    pub total_slices: u16,
    pub is_idr: bool,
    pub is_gdr_intra_refresh: bool,
    pub ltr_marked_slot: Option<u8>,
    pub encode_finish_us: u64,
    pub payload: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LtrRecoveryHint {
    pub corrupted_frame_id: u64,
    pub fallback_ltr_frame_id: u64,
    pub fallback_ltr_slot: u8,
}

pub struct DecodedFrame {
    pub handle: NativeFrameHandle,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub color_space: ColorSpace,
    pub timestamp: FrameTimestamp,
}

pub trait VideoEncoder: Send {
    fn backend(&self) -> HardwareBackend;
    fn init(&mut self, config: &EncoderConfig) -> Result<(), MediaError>;
    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<EncodedPacket, MediaError>;
    fn update_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), MediaError>;
    fn reconfigure(&mut self, config: &EncoderConfig) -> Result<(), MediaError>;
}

pub trait HardwareVideoEncoder: Send {
    fn backend(&self) -> HardwareBackend;
    fn init_pipeline(&mut self, config: &EncoderConfig) -> Result<(), MediaError>;
    fn encode_zero_copy(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        mark_ltr_slot: Option<u8>,
        ltr_recovery: Option<LtrRecoveryHint>,
        on_slice: &mut dyn FnMut(EncodedSlicePacket),
    ) -> Result<(), MediaError>;
    fn reconfigure_bitrate(
        &mut self,
        target_kbps: u32,
        max_kbps: u32,
        max_frame_bytes: Option<u32>,
    ) -> Result<(), MediaError>;
    fn switch_path_profile(&mut self, profile: PathProfile) -> Result<(), MediaError>;
}

pub trait VideoDecoder: Send {
    fn backend(&self) -> HardwareBackend;
    fn init(
        &mut self,
        codec: VideoCodecType,
        width: u32,
        height: u32,
        native_surface: Option<*mut c_void>,
    ) -> Result<(), MediaError>;
    fn decode(&mut self, encoded_au: &[u8], ts: FrameTimestamp) -> Result<Option<DecodedFrame>, MediaError>;
    fn flush(&mut self) -> Result<(), MediaError>;
}

pub trait FramePresenter: Send {
    fn attach_window(&mut self, window_handle: *mut c_void, width: u32, height: u32) -> Result<(), MediaError>;
    fn present(&mut self, frame: DecodedFrame) -> Result<(), MediaError>;
    fn resize(&mut self, width: u32, height: u32) -> Result<(), MediaError>;
    fn update_local_cursor(&mut self, x: f32, y: f32, shape: Option<&CursorShapeUpdate>);
}
