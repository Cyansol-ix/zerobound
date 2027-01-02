//! Bidirectional `0x02` microphone uplink / downlink zero-allocation audio pipelines.
//!
//! Completes the Client -> Host (`DIR_H2C = 0`, `AUDIO_FLAG_MIC_UPLINK = 0x20`) voice uplink
//! pipeline alongside the Host -> Client speaker downlink using `LowDelayAudioCodec`,
//! `AudioPacketizer`, and `WsolaSyncController` at 48 kHz (`2.5 ms / 5 ms / 10 ms` frames).

use crate::contract::{
    AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ, AudioError, AudioFrameDuration, AudioStreamConfig,
    OpusStreamCodec, WsolaSyncController,
};
use crate::imp::codec::{
    LowDelayAudioCodec, MAX_INTERLEAVED_SAMPLES, interleaved_samples, is_dtx_frame,
    samples_per_channel,
};
use crate::imp::packetizer::{
    AUDIO_FLAG_MIC_UPLINK, AudioPacketizer, MAX_SINGLE_CODED_FRAME_BYTES,
    build_audio_codec_flags_ex, is_mic_uplink_flags, parse_duration_from_flags,
    unpack_audio_packet,
};
use crate::imp::sync_wsola::AudioJitterSync;
use zb_proto::PathProfile;

/// Expands a 48 kHz mono `f32` frame into interleaved stereo (`L = R = mono[i]`) with zero
/// heap allocation. Returns the total interleaved `f32` samples written (`mono.len() * 2`).
#[inline]
pub fn mono_to_interleaved_stereo(mono: &[f32], out_stereo: &mut [f32]) -> Result<usize, AudioError> {
    let needed = mono.len().checked_mul(2).ok_or(AudioError::BufferError)?;
    if out_stereo.len() < needed {
        return Err(AudioError::BufferError);
    }
    for (i, &s) in mono.iter().enumerate() {
        out_stereo[i * 2] = s;
        out_stereo[i * 2 + 1] = s;
    }
    Ok(needed)
}

/// Downmixes interleaved stereo `f32` PCM (`L, R, ...`) into mono (`0.5 * (L + R)`) with zero
/// heap allocation. Returns mono sample count written (`stereo.len() / 2`).
#[inline]
pub fn stereo_to_mono(stereo: &[f32], out_mono: &mut [f32]) -> Result<usize, AudioError> {
    if !stereo.len().is_multiple_of(2) {
        return Err(AudioError::BufferError);
    }
    let frames = stereo.len() / 2;
    if out_mono.len() < frames {
        return Err(AudioError::BufferError);
    }
    for i in 0..frames {
        out_mono[i] = 0.5 * (stereo[i * 2] + stereo[i * 2 + 1]);
    }
    Ok(frames)
}

/// Converts little-endian signed 16-bit PCM bytes (`channels = 1` or `2`) into interleaved stereo
/// `f32` samples (`[-1.0, 1.0]`) with zero heap allocation.
pub fn pcm16_le_to_f32_stereo(
    channels: u8,
    pcm16_le: &[u8],
    out_stereo: &mut [f32],
) -> Result<usize, AudioError> {
    if channels != 1 && channels != 2 {
        return Err(AudioError::BufferError);
    }
    let bytes_per_frame = usize::from(channels) * 2;
    if !pcm16_le.len().is_multiple_of(bytes_per_frame) {
        return Err(AudioError::BufferError);
    }
    let frames = pcm16_le.len() / bytes_per_frame;
    let out_samples = frames.checked_mul(2).ok_or(AudioError::BufferError)?;
    if out_stereo.len() < out_samples {
        return Err(AudioError::BufferError);
    }
    const SCALE: f32 = 1.0 / 32768.0;
    if channels == 1 {
        for i in 0..frames {
            let s = i16::from_le_bytes([pcm16_le[i * 2], pcm16_le[i * 2 + 1]]) as f32 * SCALE;
            out_stereo[i * 2] = s;
            out_stereo[i * 2 + 1] = s;
        }
    } else {
        for i in 0..frames {
            let base = i * 4;
            let l = i16::from_le_bytes([pcm16_le[base], pcm16_le[base + 1]]) as f32 * SCALE;
            let r = i16::from_le_bytes([pcm16_le[base + 2], pcm16_le[base + 3]]) as f32 * SCALE;
            out_stereo[i * 2] = l;
            out_stereo[i * 2 + 1] = r;
        }
    }
    Ok(out_samples)
}

/// Converts interleaved stereo `f32` PCM (`[-1.0, 1.0]`) into little-endian signed 16-bit PCM
/// (`out_channels = 1` or `2`) with zero heap allocation. Returns total bytes written.
pub fn f32_stereo_to_pcm16_le(
    stereo: &[f32],
    out_channels: u8,
    out_pcm16_le: &mut [u8],
) -> Result<usize, AudioError> {
    if (out_channels != 1 && out_channels != 2) || !stereo.len().is_multiple_of(2) {
        return Err(AudioError::BufferError);
    }
    let frames = stereo.len() / 2;
    let needed_bytes = frames
        .checked_mul(usize::from(out_channels) * 2)
        .ok_or(AudioError::BufferError)?;
    if out_pcm16_le.len() < needed_bytes {
        return Err(AudioError::BufferError);
    }
    let clamp_i16 = |v: f32| -> i16 { (v.clamp(-1.0, 1.0) * 32767.0).round() as i16 };
    if out_channels == 1 {
        for i in 0..frames {
            let mono = 0.5 * (stereo[i * 2] + stereo[i * 2 + 1]);
            let bytes = clamp_i16(mono).to_le_bytes();
            out_pcm16_le[i * 2] = bytes[0];
            out_pcm16_le[i * 2 + 1] = bytes[1];
        }
    } else {
        for i in 0..frames {
            let l = clamp_i16(stereo[i * 2]).to_le_bytes();
            let r = clamp_i16(stereo[i * 2 + 1]).to_le_bytes();
            let base = i * 4;
            out_pcm16_le[base] = l[0];
            out_pcm16_le[base + 1] = l[1];
            out_pcm16_le[base + 2] = r[0];
            out_pcm16_le[base + 3] = r[1];
        }
    }
    Ok(needed_bytes)
}

/// Zero-allocation Client -> Host (`0x02`, `AUDIO_FLAG_MIC_UPLINK`) microphone encoder & packetizer.
pub struct AudioUplinkPipeline {
    codec: LowDelayAudioCodec,
    packetizer: AudioPacketizer,
    frame_duration: AudioFrameDuration,
    stereo_scratch: [f32; MAX_INTERLEAVED_SAMPLES],
    encoded_scratch: [u8; MAX_SINGLE_CODED_FRAME_BYTES],
}

impl AudioUplinkPipeline {
    /// Creates a new microphone uplink pipeline tuned for `path_profile` and `frame_duration`.
    pub fn new(
        path_profile: PathProfile,
        frame_duration: AudioFrameDuration,
    ) -> Result<Self, AudioError> {
        let is_wan = matches!(path_profile, PathProfile::WanP2p { .. });
        let cfg = AudioStreamConfig {
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_duration,
            bitrate_kbps: if is_wan { 64 } else { 96 },
            enable_inband_fec: true,
            enable_dtx: true,
        };
        let mut codec = LowDelayAudioCodec::new(cfg)?;
        codec.adapt_to_path_profile(path_profile)?;
        // Preserve caller-selected frame duration (e.g., 10ms live capture cadence) across
        // path profile transitions while keeping path-adaptive FEC and loss floors.
        let mut pinned_cfg = codec.config();
        pinned_cfg.frame_duration = frame_duration;
        codec.configure(&pinned_cfg)?;
        let red_cnt = if is_wan { 1 } else { 0 };
        Ok(Self {
            codec,
            packetizer: AudioPacketizer::new(red_cnt),
            frame_duration,
            stereo_scratch: [0.0; MAX_INTERLEAVED_SAMPLES],
            encoded_scratch: [0u8; MAX_SINGLE_CODED_FRAME_BYTES],
        })
    }

    #[inline]
    pub const fn frame_duration(&self) -> AudioFrameDuration {
        self.frame_duration
    }

    #[inline]
    pub fn samples_per_channel(&self) -> usize {
        samples_per_channel(self.frame_duration)
    }

    pub fn apply_path_profile(&mut self, profile: PathProfile) -> Result<(), AudioError> {
        self.codec.adapt_to_path_profile(profile)?;
        let is_wan = matches!(profile, PathProfile::WanP2p { .. });
        let mut pinned_cfg = self.codec.config();
        pinned_cfg.frame_duration = self.frame_duration;
        pinned_cfg.bitrate_kbps = if is_wan { 64 } else { 96 };
        self.codec.configure(&pinned_cfg)?;
        let red_cnt = if is_wan { 1 } else { 0 };
        self.packetizer.set_red_count(red_cnt);
        Ok(())
    }

    pub fn update_loss_hint(&mut self, packet_loss_permille: u16) -> Result<(), AudioError> {
        self.codec.update_loss_hint(packet_loss_permille)?;
        if packet_loss_permille >= 30 {
            self.packetizer.set_red_count(2);
        } else if packet_loss_permille >= 10 {
            self.packetizer.set_red_count(1);
        }
        Ok(())
    }

    /// Encodes a 48 kHz mono (`channels = 1`) or interleaved stereo (`channels = 2`) `f32` frame
    /// and packs it into a complete `0x02` `AudioPacketHeader + payload` buffer with
    /// `AUDIO_FLAG_MIC_UPLINK` set. Performs zero heap allocations.
    pub fn encode_and_packetize_f32(
        &mut self,
        channels: u8,
        pcm_f32: &[f32],
        capture_ts_us: u64,
        out_packet: &mut [u8],
    ) -> Result<usize, AudioError> {
        let n_ch = samples_per_channel(self.frame_duration);
        let n_stereo = interleaved_samples(self.frame_duration);
        let stereo_slice: &[f32] = match channels {
            1 => {
                if pcm_f32.len() != n_ch {
                    return Err(AudioError::BufferError);
                }
                let written = mono_to_interleaved_stereo(pcm_f32, &mut self.stereo_scratch[..n_stereo])?;
                &self.stereo_scratch[..written]
            }
            2 => {
                if pcm_f32.len() != n_stereo {
                    return Err(AudioError::BufferError);
                }
                pcm_f32
            }
            _ => return Err(AudioError::BufferError),
        };

        let coded_len = self.codec.encode_f32(stereo_slice, &mut self.encoded_scratch)?;
        let is_dtx = is_dtx_frame(&self.encoded_scratch[..coded_len]);
        let flags = build_audio_codec_flags_ex(
            self.frame_duration,
            is_dtx,
            self.codec.is_inband_fec_active(),
            channels == 2,
            true,
        );
        debug_assert!((flags & AUDIO_FLAG_MIC_UPLINK) != 0);
        self.packetizer.packetize(
            capture_ts_us,
            flags,
            &self.encoded_scratch[..coded_len],
            out_packet,
        )
    }

    #[inline]
    pub const fn next_seq(&self) -> u32 {
        self.packetizer.next_seq()
    }
}

/// Zero-allocation Host-side receiver for Client -> Host `0x02` microphone uplink packets.
/// Decodes primary and redundant frames with packet-loss concealment (PLC) and optional
/// jitter buffering (`video_clock_us = 0`, independent of Host video clock).
pub struct AudioUplinkReceiver {
    codec: LowDelayAudioCodec,
    sync: AudioJitterSync,
    last_seq: Option<u32>,
    packets_decoded: u64,
    recovered_frames: u64,
    plc_frames: u64,
}

impl AudioUplinkReceiver {
    pub fn new(
        path_profile: PathProfile,
        frame_duration: AudioFrameDuration,
    ) -> Result<Self, AudioError> {
        let cfg = AudioStreamConfig {
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_duration,
            bitrate_kbps: 96,
            enable_inband_fec: true,
            enable_dtx: true,
        };
        let mut codec = LowDelayAudioCodec::new(cfg)?;
        codec.adapt_to_path_profile(path_profile)?;
        let mut pinned_cfg = codec.config();
        pinned_cfg.frame_duration = frame_duration;
        codec.configure(&pinned_cfg)?;
        Ok(Self {
            codec,
            sync: AudioJitterSync::new(path_profile),
            last_seq: None,
            packets_decoded: 0,
            recovered_frames: 0,
            plc_frames: 0,
        })
    }

    #[inline]
    pub const fn packets_decoded(&self) -> u64 {
        self.packets_decoded
    }

    #[inline]
    pub const fn recovered_frames(&self) -> u64 {
        self.recovered_frames
    }

    #[inline]
    pub const fn plc_frames(&self) -> u64 {
        self.plc_frames
    }

    /// Decodes an inbound `0x02` microphone uplink packet into interleaved 48 kHz stereo `f32`
    /// samples in `out_stereo_pcm`. Rejects non-uplink packets unless `require_uplink_flag` is
    /// false. Performs zero heap allocations.
    pub fn decode_uplink_packet(
        &mut self,
        packet: &[u8],
        require_uplink_flag: bool,
        out_stereo_pcm: &mut [f32],
    ) -> Result<(usize, bool), AudioError> {
        let parsed = unpack_audio_packet(packet)?;
        let is_uplink = is_mic_uplink_flags(parsed.header.codec_flags);
        if require_uplink_flag && !is_uplink {
            return Err(AudioError::Opus(
                "expected AUDIO_FLAG_MIC_UPLINK packet on mic uplink receiver".to_owned(),
            ));
        }
        if let Some(dur) = parse_duration_from_flags(parsed.header.codec_flags) {
            if dur != self.codec.config().frame_duration {
                let mut next_cfg = self.codec.config();
                next_cfg.frame_duration = dur;
                self.codec.configure(&next_cfg)?;
            }
        }

        // Track sequence continuity and recover 1-frame gaps from attached redundant payload or LBRR.
        let seq = parsed.header.frame_seq;
        if let Some(prev) = self.last_seq {
            let delta = seq.wrapping_sub(prev);
            if delta == 0 || delta > 10_000 {
                // Duplicate or stale out-of-order frame.
                return Ok((0, is_uplink));
            }
            if delta == 2 {
                if let Some(red0) = parsed.redundant_frame(0) {
                    let mut discard = [0.0f32; MAX_INTERLEAVED_SAMPLES];
                    if self.codec.decode_f32(Some(red0), &mut discard, false).is_ok() {
                        self.recovered_frames = self.recovered_frames.saturating_add(1);
                    }
                } else {
                    let mut discard = [0.0f32; MAX_INTERLEAVED_SAMPLES];
                    let _ = self.codec.decode_f32(None, &mut discard, false);
                    self.plc_frames = self.plc_frames.saturating_add(1);
                }
            }
        }
        self.last_seq = Some(seq);

        let decoded_samples = self
            .codec
            .decode_f32(Some(parsed.primary), out_stereo_pcm, false)?;
        let _ = self.sync.push_audio_frame(
            parsed.header.capture_ts_us,
            &out_stereo_pcm[..decoded_samples],
        );
        self.packets_decoded = self.packets_decoded.saturating_add(1);
        Ok((decoded_samples, is_uplink))
    }

    /// Pulls jitter-smoothed interleaved stereo `f32` PCM for playback into the host virtual
    /// microphone sink (independent of video clock).
    pub fn pull_smoothed_stereo(&mut self, out_stereo_pcm: &mut [f32]) -> usize {
        self.sync.pop_synced_pcm(0, out_stereo_pcm)
    }
}
