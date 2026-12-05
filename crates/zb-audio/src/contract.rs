use thiserror::Error;
use zb_proto::PathProfile;

pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AV_SYNC_TOLERANCE_MS: f32 = 15.0;
pub const AV_RESAMPLE_ADJUST_MAX_RATIO: f32 = 0.005; // +/- 0.5%
pub const AV_DROP_THRESHOLD_MS: f32 = 60.0;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("audio device unavailable: {0}")]
    DeviceUnavailable(String),
    #[error("opus codec error: {0}")]
    Opus(String),
    #[error("buffer overflow or underflow")]
    BufferError,
    #[error("unsupported platform operation")]
    UnsupportedPlatform,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFrameDuration {
    Ms2_5 = 0,
    Ms5 = 1,
    Ms10 = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioStreamConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub frame_duration: AudioFrameDuration,
    pub bitrate_kbps: u32,
    pub enable_inband_fec: bool,
    pub enable_dtx: bool,
}

impl Default for AudioStreamConfig {
    fn default() -> Self {
        Self {
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_duration: AudioFrameDuration::Ms5,
            bitrate_kbps: 128,
            enable_inband_fec: true,
            enable_dtx: true,
        }
    }
}

pub trait AudioCapturer: Send {
    fn start(&mut self, sample_rate: u32, channels: u16) -> Result<(), AudioError>;
    fn read_pcm(&mut self, out_interleaved_f32: &mut [f32]) -> Result<usize, AudioError>;
    fn stop(&mut self);
}

pub trait AudioPlayer: Send {
    fn start(&mut self, sample_rate: u32, channels: u16, target_buffer_ms: u32) -> Result<(), AudioError>;
    fn write_pcm(&mut self, in_interleaved_f32: &[f32]) -> Result<usize, AudioError>;
    fn current_latency_ms(&self) -> f32;
    fn stop(&mut self);
}

pub trait OpusStreamCodec: Send {
    fn configure(&mut self, config: &AudioStreamConfig) -> Result<(), AudioError>;
    fn update_loss_hint(&mut self, packet_loss_permille: u16) -> Result<(), AudioError>;
    fn encode_f32(&mut self, pcm: &[f32], out_opus: &mut [u8]) -> Result<usize, AudioError>;
    fn decode_f32(&mut self, opus_packet: Option<&[u8]>, out_pcm: &mut [f32], decode_fec: bool)
        -> Result<usize, AudioError>;
}

pub trait WsolaSyncController: Send {
    fn update_path_profile(&mut self, profile: PathProfile);
    fn push_audio_frame(&mut self, capture_ts_us: u64, pcm: &[f32]) -> Result<(), AudioError>;
    fn pop_synced_pcm(&mut self, video_clock_us: u64, out_pcm: &mut [f32]) -> usize;
}
