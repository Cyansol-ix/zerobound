use crate::contract::{
    AudioError, AudioFrameDuration, AudioStreamConfig, OpusStreamCodec, AUDIO_CHANNELS,
    AUDIO_SAMPLE_RATE_HZ,
};
use zb_proto::PathProfile;

/// Magic high-nibble for normal coded frames (`0xA0 | duration_code`).
const MAGIC_FRAME_BASE: u8 = 0xA0;
/// Magic high-nibble for 2-byte DTX comfort-noise frames (`0xD0 | duration_code`).
const MAGIC_DTX_BASE: u8 = 0xD0;
const MAGIC_MASK: u8 = 0xF0;
const DURATION_MASK: u8 = 0x03;

/// Bit flags inside byte 1 of a coded audio frame.
const FRAME_FLAG_HAS_FEC: u8 = 0x01;
const FRAME_FLAG_HAS_HI: u8 = 0x02;
const FRAME_FLAG_LO_BITS_SHIFT: u8 = 2;

/// Maximum per-channel samples in a single frame (10 ms @ 48 kHz = 480).
pub const MAX_SAMPLES_PER_CHANNEL: usize = 480;
/// Maximum interleaved stereo samples in a single frame (10 ms @ 48 kHz = 960).
pub const MAX_INTERLEAVED_SAMPLES: usize = MAX_SAMPLES_PER_CHANNEL * AUDIO_CHANNELS as usize;
/// Maximum subband samples per channel (`480 / 2 = 240`).
const MAX_SUBBAND_SAMPLES: usize = MAX_SAMPLES_PER_CHANNEL / 2;

/// Continuous silence duration before entering DTX comfort-noise mode (400 ms @ 48 kHz).
pub const DTX_SILENCE_THRESHOLD_MS: u32 = 400;
const DTX_SILENCE_THRESHOLD_SAMPLES: u32 =
    (AUDIO_SAMPLE_RATE_HZ / 1000) * DTX_SILENCE_THRESHOLD_MS;
/// RMS amplitude threshold (~ -74 dBFS) below which a frame is considered silent for DTX.
const DTX_SILENCE_RMS_THRESHOLD: f32 = 2.0e-4;

/// WanP2p floor packet-loss hint (5% = 50 permille).
pub const WAN_P2P_FLOOR_LOSS_PERMILLE: u16 = 50;

/// Fixed scratch capacity for cached previous-frame LBRR FEC payload.
const MAX_LBRR_BYTES: usize = 256;

/// Power-of-two decoder history capacity for pitch-synchronous PLC (~42.6 ms @ 48 kHz).
const PLC_HIST_CAP: usize = 2048;
const PLC_HIST_MASK: usize = PLC_HIST_CAP - 1;
const PLC_MIN_PITCH: usize = 48; // 1000 Hz
const PLC_MAX_PITCH: usize = 480; // 100 Hz
const PLC_MAX_OLA: usize = 48;
const PLC_RECOVERY_XFADE: usize = 48; // 1 ms click-free recovery ramp

/// 4 unconditionally BIBO-stable closed-loop predictors (all poles strictly inside unit circle).
/// Index 0: zero-order (impulses / white noise)
/// Index 1: leaky 1st-order (`a1 = 0.9375`)
/// Index 2: damped 2nd-order (`a1 = 1.50, a2 = -0.5625`, poles `r = 0.75`)
/// Index 3: tonal 2nd-order (`a1 = 1.875, a2 = -0.90625`, poles `r = 0.952`)
const PREDICTOR_COEFFS: [(f32, f32); 4] = [
    (0.0, 0.0),
    (0.9375, 0.0),
    (1.5, -0.5625),
    (1.875, -0.90625),
];

/// Return per-channel sample count for the given frame duration at 48 kHz.
#[inline]
pub const fn samples_per_channel(duration: AudioFrameDuration) -> usize {
    match duration {
        AudioFrameDuration::Ms2_5 => 120,
        AudioFrameDuration::Ms5 => 240,
        AudioFrameDuration::Ms10 => 480,
    }
}

/// Return interleaved stereo sample count (`samples_per_channel * 2`) at 48 kHz.
#[inline]
pub const fn interleaved_samples(duration: AudioFrameDuration) -> usize {
    samples_per_channel(duration) * AUDIO_CHANNELS as usize
}

/// Return the subband block size (exact divisor of `samples_per_channel / 2`).
#[inline]
const fn subband_block_len(duration: AudioFrameDuration) -> usize {
    match duration {
        AudioFrameDuration::Ms2_5 => 20, // 60 / 20 = 3 blocks per channel
        AudioFrameDuration::Ms5 => 40,   // 120 / 40 = 3 blocks per channel
        AudioFrameDuration::Ms10 => 40,  // 240 / 40 = 6 blocks per channel
    }
}

#[inline]
const fn duration_from_code(code: u8) -> Option<AudioFrameDuration> {
    match code & DURATION_MASK {
        0 => Some(AudioFrameDuration::Ms2_5),
        1 => Some(AudioFrameDuration::Ms5),
        2 => Some(AudioFrameDuration::Ms10),
        _ => None,
    }
}

/// Inspect whether an encoded frame slice is a 2-byte DTX comfort-noise frame.
#[inline]
pub fn is_dtx_frame(packet: &[u8]) -> bool {
    packet.len() == 2 && (packet[0] & MAGIC_MASK) == MAGIC_DTX_BASE
}

/// Inspect whether an encoded frame slice carries an embedded In-Band FEC (LBRR) payload.
#[inline]
pub fn has_embedded_fec(packet: &[u8]) -> bool {
    packet.len() >= 2
        && (packet[0] & MAGIC_MASK) == MAGIC_FRAME_BASE
        && (packet[1] & FRAME_FLAG_HAS_FEC) != 0
}

/// Encode a non-negative `f32` scale into a 10-bit custom float (5-bit exp, 5-bit mantissa)
/// rounding UP so reconstructed scale is always `>= val` (zero clipping guarantee).
#[inline]
fn encode_scale_10bit(val: f32) -> u16 {
    if !val.is_finite() || val <= 1.0e-8 {
        return 0;
    }
    let bits = val.to_bits();
    let raw_exp = ((bits >> 23) & 0xFF) as i32 - 127;
    let raw_mant = (bits >> 18) & 0x1F;
    let frac_rem = bits & 0x0003_FFFF;

    let mut exp = raw_exp + 24;
    let mut mant = raw_mant + u32::from(frac_rem != 0);
    if mant >= 32 {
        mant = 0;
        exp += 1;
    }
    if exp < 0 {
        return 1;
    }
    if exp > 31 {
        return 1023;
    }
    let q = ((exp as u16) << 5) | (mant as u16);
    if q == 0 {
        1
    } else {
        q
    }
}

/// Decode a 10-bit custom float scale back to `f32`.
#[inline]
fn decode_scale_10bit(q: u16) -> f32 {
    if q == 0 {
        return 0.0;
    }
    let exp = ((q >> 5) & 0x1F) as i32;
    let mant = (q & 0x1F) as u32;
    let pow2 = f32::from_bits(((exp - 24 + 127) as u32) << 23);
    (1.0 + mant as f32 * (1.0 / 32.0)) * pow2
}

/// Quantize a predictor seed sample (`[-2.0, 2.0)`) to Q14 `i16`.
#[inline]
fn encode_seed_i16(v: f32) -> i16 {
    (v * 16_384.0).round().clamp(-32_767.0, 32_767.0) as i16
}

/// Dequantize a Q14 `i16` seed sample back to `f32`.
#[inline]
fn decode_seed_i16(v: i16) -> f32 {
    v as f32 * (1.0 / 16_384.0)
}

#[inline]
fn packed_bytes_for_block(block_len: usize, bits: u8) -> usize {
    match bits {
        0 => 0,
        2 => (block_len * 2).div_ceil(8),
        3 => (block_len * 3).div_ceil(8),
        4 => (block_len * 4).div_ceil(8),
        _ => 0,
    }
}

#[inline]
fn bits_to_code(bits: u8) -> u8 {
    match bits {
        2 => 1,
        3 => 2,
        4 => 3,
        _ => 0,
    }
}

#[inline]
fn code_to_bits(code: u8) -> u8 {
    match code & 0x03 {
        1 => 2,
        2 => 3,
        3 => 4,
        _ => 0,
    }
}

/// Pack `symbols[..len]` (each `bits` wide: 2, 3, or 4) LSB-first into `out`.
fn pack_symbols(symbols: &[u8], bits: u8, out: &mut [u8]) -> Result<usize, AudioError> {
    let needed = packed_bytes_for_block(symbols.len(), bits);
    if out.len() < needed {
        return Err(AudioError::BufferError);
    }
    for b in out.iter_mut().take(needed) {
        *b = 0;
    }
    let mask = (1u32 << bits) - 1;
    let mut bit_pos = 0usize;
    for &sym in symbols {
        let val = (sym as u32) & mask;
        let byte_idx = bit_pos >> 3;
        let shift = bit_pos & 7;
        out[byte_idx] |= (val << shift) as u8;
        if shift + bits as usize > 8 {
            out[byte_idx + 1] |= (val >> (8 - shift)) as u8;
        }
        bit_pos += bits as usize;
    }
    Ok(needed)
}

/// Unpack `len` symbols (each `bits` wide: 2, 3, or 4) LSB-first from `input` into `out_syms`.
fn unpack_symbols(
    input: &[u8],
    bits: u8,
    len: usize,
    out_syms: &mut [u8],
) -> Result<usize, AudioError> {
    let needed = packed_bytes_for_block(len, bits);
    if input.len() < needed || out_syms.len() < len {
        return Err(AudioError::BufferError);
    }
    let mask = (1u32 << bits) - 1;
    let mut bit_pos = 0usize;
    for slot in out_syms.iter_mut().take(len) {
        let byte_idx = bit_pos >> 3;
        let shift = bit_pos & 7;
        let mut raw = (input[byte_idx] as u32) >> shift;
        if shift + bits as usize > 8 {
            raw |= (input[byte_idx + 1] as u32) << (8 - shift);
        }
        *slot = (raw & mask) as u8;
        bit_pos += bits as usize;
    }
    Ok(needed)
}

/// Encode a single subband block using closed-loop adaptive 2nd-order DPCM.
/// Updates `p1, p2` to the reconstructed tail samples and writes reconstructed values into `rec_out`.
fn encode_dpcm_block(
    samples: &[f32],
    bits: u8,
    p1: &mut f32,
    p2: &mut f32,
    rec_out: &mut [f32],
    sym_scratch: &mut [u8; 40],
    out: &mut [u8],
) -> Result<usize, AudioError> {
    let len = samples.len();
    if out.len() < 2 {
        return Err(AudioError::BufferError);
    }

    // 1. Pick the predictor mode minimizing open-loop peak residual across the block.
    let mut best_mode = 0u8;
    let mut best_max = f32::INFINITY;
    for (mode_idx, &(a1, a2)) in PREDICTOR_COEFFS.iter().enumerate() {
        let mut s1 = *p1;
        let mut s2 = *p2;
        let mut max_err = 0.0f32;
        for &x in samples {
            let pred = a1 * s1 + a2 * s2;
            let err = (x - pred).abs();
            if err > max_err {
                max_err = err;
            }
            s2 = s1;
            s1 = x;
        }
        if max_err < best_max {
            best_max = max_err;
            best_mode = mode_idx as u8;
        }
    }

    // Silent block fast path.
    if best_max <= 1.0e-7 || bits == 0 {
        let hdr = u16::from(best_mode) << 10;
        out[0..2].copy_from_slice(&hdr.to_le_bytes());
        let (a1, a2) = PREDICTOR_COEFFS[best_mode as usize];
        for r in rec_out.iter_mut().take(len) {
            let pred = a1 * *p1 + a2 * *p2;
            *r = pred;
            *p2 = *p1;
            *p1 = pred;
        }
        return Ok(2);
    }

    let (a1, a2) = PREDICTOR_COEFFS[best_mode as usize];
    let half_levels = (1u32 << (bits - 1)) as f32;
    let max_idx = (1i32 << bits) - 1;
    let headroom = match bits {
        4 => 1.15,
        3 => 1.25,
        _ => 1.45,
    };

    // 2. Closed-loop quantization with single automatic scale bump if slope overload occurs.
    let mut trial_max = best_max * headroom;
    let mut chosen_q_scale = encode_scale_10bit(trial_max / half_levels);
    let mut final_p1 = *p1;
    let mut final_p2 = *p2;

    for attempt in 0..2 {
        let step = decode_scale_10bit(chosen_q_scale).max(1.0e-7);
        let inv_step = 1.0 / step;
        let mut s1 = *p1;
        let mut s2 = *p2;
        let mut peak_res = 0.0f32;

        for i in 0..len {
            let pred = a1 * s1 + a2 * s2;
            let res = samples[i] - pred;
            let abs_res = res.abs();
            if abs_res > peak_res {
                peak_res = abs_res;
            }
            let q = ((res * inv_step) + half_levels).floor() as i32;
            let idx = q.clamp(0, max_idx) as u8;
            sym_scratch[i] = idx;
            let deq = ((idx as i32 - half_levels as i32) as f32 + 0.5) * step;
            let rec = (pred + deq).clamp(-2.0, 2.0);
            rec_out[i] = rec;
            s2 = s1;
            s1 = rec;
        }

        final_p1 = s1;
        final_p2 = s2;

        if attempt == 0 && peak_res > half_levels * step * 1.05 {
            trial_max = peak_res * 1.35;
            chosen_q_scale = encode_scale_10bit(trial_max / half_levels);
        } else {
            break;
        }
    }

    *p1 = final_p1;
    *p2 = final_p2;

    let bit_code = bits_to_code(bits);
    let hdr: u16 =
        (chosen_q_scale & 0x03FF) | (u16::from(best_mode & 0x03) << 10) | (u16::from(bit_code) << 12);
    out[0..2].copy_from_slice(&hdr.to_le_bytes());

    let packed = pack_symbols(&sym_scratch[..len], bits, &mut out[2..])?;
    Ok(2 + packed)
}

/// Decode a single DPCM subband block into `rec_out`, updating predictor state `p1, p2`.
fn decode_dpcm_block(
    input: &[u8],
    len: usize,
    p1: &mut f32,
    p2: &mut f32,
    rec_out: &mut [f32],
    sym_scratch: &mut [u8; 40],
) -> Result<usize, AudioError> {
    if input.len() < 2 || rec_out.len() < len {
        return Err(AudioError::BufferError);
    }
    let hdr = u16::from_le_bytes([input[0], input[1]]);
    let q_scale = hdr & 0x03FF;
    let mode = ((hdr >> 10) & 0x03) as usize;
    let bit_code = ((hdr >> 12) & 0x03) as u8;
    let bits = code_to_bits(bit_code);
    let (a1, a2) = PREDICTOR_COEFFS[mode];

    if bits == 0 || q_scale == 0 {
        for r in rec_out.iter_mut().take(len) {
            let pred = a1 * *p1 + a2 * *p2;
            *r = pred;
            *p2 = *p1;
            *p1 = pred;
        }
        return Ok(2);
    }

    let step = decode_scale_10bit(q_scale);
    let half_levels = 1i32 << (bits - 1);
    let consumed = unpack_symbols(&input[2..], bits, len, &mut sym_scratch[..len])?;

    for i in 0..len {
        let pred = a1 * *p1 + a2 * *p2;
        let deq = ((sym_scratch[i] as i32 - half_levels) as f32 + 0.5) * step;
        let rec = (pred + deq).clamp(-2.0, 2.0);
        rec_out[i] = rec;
        *p2 = *p1;
        *p1 = rec;
    }
    Ok(2 + consumed)
}

/// Encode a direct zero-order 2-bit high-band residual block.
fn encode_hi_block(
    samples: &[f32],
    sym_scratch: &mut [u8; 40],
    out: &mut [u8],
) -> Result<usize, AudioError> {
    let len = samples.len();
    if out.len() < 2 {
        return Err(AudioError::BufferError);
    }
    let mut max_abs = 0.0f32;
    for &x in samples {
        let a = x.abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    let q_scale = encode_scale_10bit(max_abs * 0.5);
    let step = decode_scale_10bit(q_scale).max(1.0e-7);
    let inv_step = 1.0 / step;
    for i in 0..len {
        let q = ((samples[i] * inv_step) + 2.0).floor() as i32;
        sym_scratch[i] = q.clamp(0, 3) as u8;
    }
    let hdr = (q_scale & 0x03FF) | (1u16 << 12);
    out[0..2].copy_from_slice(&hdr.to_le_bytes());
    let packed = pack_symbols(&sym_scratch[..len], 2, &mut out[2..])?;
    Ok(2 + packed)
}

/// Decode a direct zero-order 2-bit high-band residual block.
fn decode_hi_block(
    input: &[u8],
    len: usize,
    rec_out: &mut [f32],
    sym_scratch: &mut [u8; 40],
) -> Result<usize, AudioError> {
    if input.len() < 2 || rec_out.len() < len {
        return Err(AudioError::BufferError);
    }
    let hdr = u16::from_le_bytes([input[0], input[1]]);
    let q_scale = hdr & 0x03FF;
    let step = decode_scale_10bit(q_scale);
    let consumed = unpack_symbols(&input[2..], 2, len, &mut sym_scratch[..len])?;
    for i in 0..len {
        rec_out[i] = ((sym_scratch[i] as i32 - 2) as f32 + 0.5) * step;
    }
    Ok(2 + consumed)
}

/// Predict high-band lifting coefficients from reconstructed low-band samples (`1/8` spline lifting).
#[inline]
fn predict_hi_from_lo(lo: &[f32], seed_prev1: f32, hi_pred: &mut [f32]) {
    let n = lo.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        hi_pred[0] = 0.25 * (seed_prev1 - lo[0]);
        return;
    }
    hi_pred[0] = 0.125 * (seed_prev1 - lo[1]);
    for k in 1..(n - 1) {
        hi_pred[k] = 0.125 * (lo[k - 1] - lo[k + 1]);
    }
    hi_pred[n - 1] = 0.25 * (lo[n - 2] - lo[n - 1]);
}

/// Low-delay 48 kHz Stereo audio codec implementing `OpusStreamCodec` with:
/// - Lifting 2-band subband + closed-loop 2nd-order adaptive predictive block-ADPCM;
/// - Real-time 400 ms DTX silence suppression emitting 2-byte comfort-noise frames;
/// - Embedded In-Band FEC (LBRR) previous-frame recovery;
/// - Pitch-synchronous overlap-add (PSOLA) waveform-extrapolation PLC with progressive fade-out;
/// - Zero heap allocation during `encode_f32` and `decode_f32`.
pub struct LowDelayAudioCodec {
    config: AudioStreamConfig,
    path_profile: PathProfile,
    raw_loss_permille: u16,
    effective_loss_permille: u16,

    // Encoder predictor seed history (last two low-band samples per channel).
    enc_lo_prev1: [f32; 2],
    enc_lo_prev2: [f32; 2],
    enc_initialized: bool,

    // DTX silence detector state.
    silent_samples: u32,
    dtx_active: bool,
    dtx_refresh_samples: u32,
    dtx_should_tx_sid: bool,

    // Cached compact LBRR encoding of the previous frame for In-Band FEC embedding.
    prev_lbrr_buf: [u8; MAX_LBRR_BYTES],
    prev_lbrr_len: usize,

    // Decoder comfort-noise deterministic PRNG state.
    cng_rng: u32,

    // Decoder history ring buffer for pitch-synchronous PLC.
    hist_l: [f32; PLC_HIST_CAP],
    hist_r: [f32; PLC_HIST_CAP],
    hist_write: usize,
    hist_filled: usize,

    // PLC synthesis state.
    plc_loss_streak: u32,
    plc_period: usize,
    plc_phase: usize,
    plc_cycle_l: [f32; PLC_MAX_PITCH],
    plc_cycle_r: [f32; PLC_MAX_PITCH],
    plc_ola_l: [f32; PLC_MAX_OLA],
    plc_ola_r: [f32; PLC_MAX_OLA],
    plc_ola_len: usize,
    plc_tail_l: [f32; PLC_RECOVERY_XFADE],
    plc_tail_r: [f32; PLC_RECOVERY_XFADE],
    plc_needs_recovery_xfade: bool,

    // Pre-allocated zero-heap scratch buffers for encode/decode hot paths.
    lo_l: [f32; MAX_SUBBAND_SAMPLES],
    lo_r: [f32; MAX_SUBBAND_SAMPLES],
    lo_rec_l: [f32; MAX_SUBBAND_SAMPLES],
    lo_rec_r: [f32; MAX_SUBBAND_SAMPLES],
    hi_l: [f32; MAX_SUBBAND_SAMPLES],
    hi_r: [f32; MAX_SUBBAND_SAMPLES],
    hi_pred_l: [f32; MAX_SUBBAND_SAMPLES],
    hi_pred_r: [f32; MAX_SUBBAND_SAMPLES],
    hi_res_l: [f32; MAX_SUBBAND_SAMPLES],
    hi_res_r: [f32; MAX_SUBBAND_SAMPLES],
    sym_scratch: [u8; 40],
    next_lbrr_scratch: [u8; MAX_LBRR_BYTES],
}

impl LowDelayAudioCodec {
    /// Construct a new `LowDelayAudioCodec` validated against `config`.
    pub fn new(config: AudioStreamConfig) -> Result<Self, AudioError> {
        let mut codec = Self {
            config: AudioStreamConfig::default(),
            path_profile: PathProfile::Lan { fec_ratio_pct: 0 },
            raw_loss_permille: 0,
            effective_loss_permille: 0,
            enc_lo_prev1: [0.0; 2],
            enc_lo_prev2: [0.0; 2],
            enc_initialized: false,
            silent_samples: 0,
            dtx_active: false,
            dtx_refresh_samples: 0,
            dtx_should_tx_sid: false,
            prev_lbrr_buf: [0u8; MAX_LBRR_BYTES],
            prev_lbrr_len: 0,
            cng_rng: 0x5A42_1337,
            hist_l: [0.0; PLC_HIST_CAP],
            hist_r: [0.0; PLC_HIST_CAP],
            hist_write: 0,
            hist_filled: 0,
            plc_loss_streak: 0,
            plc_period: 120,
            plc_phase: 0,
            plc_cycle_l: [0.0; PLC_MAX_PITCH],
            plc_cycle_r: [0.0; PLC_MAX_PITCH],
            plc_ola_l: [0.0; PLC_MAX_OLA],
            plc_ola_r: [0.0; PLC_MAX_OLA],
            plc_ola_len: 0,
            plc_tail_l: [0.0; PLC_RECOVERY_XFADE],
            plc_tail_r: [0.0; PLC_RECOVERY_XFADE],
            plc_needs_recovery_xfade: false,
            lo_l: [0.0; MAX_SUBBAND_SAMPLES],
            lo_r: [0.0; MAX_SUBBAND_SAMPLES],
            lo_rec_l: [0.0; MAX_SUBBAND_SAMPLES],
            lo_rec_r: [0.0; MAX_SUBBAND_SAMPLES],
            hi_l: [0.0; MAX_SUBBAND_SAMPLES],
            hi_r: [0.0; MAX_SUBBAND_SAMPLES],
            hi_pred_l: [0.0; MAX_SUBBAND_SAMPLES],
            hi_pred_r: [0.0; MAX_SUBBAND_SAMPLES],
            hi_res_l: [0.0; MAX_SUBBAND_SAMPLES],
            hi_res_r: [0.0; MAX_SUBBAND_SAMPLES],
            sym_scratch: [0u8; 40],
            next_lbrr_scratch: [0u8; MAX_LBRR_BYTES],
        };
        codec.configure(&config)?;
        Ok(codec)
    }

    /// Adapt frame duration, In-Band FEC, and packet-loss floor to the active `PathProfile`:
    /// - `PathProfile::Lan`: `5 ms` frames, loss floor `0%`.
    /// - `PathProfile::WanP2p`: `10 ms` frames, forced In-Band FEC, loss floor `>= 5%` (`50` permille).
    pub fn adapt_to_path_profile(&mut self, profile: PathProfile) -> Result<(), AudioError> {
        self.path_profile = profile;
        match profile {
            PathProfile::Lan { .. } => {
                self.config.frame_duration = AudioFrameDuration::Ms5;
                self.effective_loss_permille = self.raw_loss_permille;
            }
            PathProfile::WanP2p { .. } => {
                self.config.frame_duration = AudioFrameDuration::Ms10;
                self.config.enable_inband_fec = true;
                self.effective_loss_permille =
                    self.raw_loss_permille.max(WAN_P2P_FLOOR_LOSS_PERMILLE);
            }
        }
        // Reset cached LBRR across frame-duration changes so embedded FEC always matches duration.
        self.prev_lbrr_len = 0;
        Ok(())
    }

    /// Current active `AudioStreamConfig`.
    #[inline]
    pub const fn config(&self) -> AudioStreamConfig {
        self.config
    }

    /// Current active `PathProfile`.
    #[inline]
    pub const fn path_profile(&self) -> PathProfile {
        self.path_profile
    }

    /// Effective packet-loss hint in permille (`0..=1000`), including `WanP2p` `>= 50` floor.
    #[inline]
    pub const fn effective_loss_permille(&self) -> u16 {
        self.effective_loss_permille
    }

    /// Returns `true` when LBRR In-Band FEC embedding is active for the current path and loss hint:
    /// - `PathProfile::Lan` with `0` loss permille: `false` (skip unnecessary LBRR wire overhead).
    /// - `PathProfile::WanP2p` or `effective_loss_permille > 0` (with `enable_inband_fec`): `true`.
    #[inline]
    pub const fn is_inband_fec_active(&self) -> bool {
        self.config.enable_inband_fec
            && (matches!(self.path_profile, PathProfile::WanP2p { .. })
                || self.effective_loss_permille > 0)
    }

    /// Whether the encoder is currently in DTX silence suppression mode.
    #[inline]
    pub const fn is_dtx_active(&self) -> bool {
        self.dtx_active
    }

    /// Returns `true` when the latest DTX frame falls on the 400 ms comfort-noise keepalive boundary.
    #[inline]
    pub const fn should_transmit_dtx_keepalive(&self) -> bool {
        self.dtx_should_tx_sid
    }

    /// Recommended packet-level `AudioPacketHeader::red_cnt` (`0..=2`) for the current loss rate.
    #[inline]
    pub const fn recommended_red_count(&self) -> u8 {
        match self.path_profile {
            PathProfile::Lan { .. } => {
                if self.effective_loss_permille >= 30 {
                    1
                } else {
                    0
                }
            }
            PathProfile::WanP2p { .. } => {
                if self.effective_loss_permille >= 100 {
                    2
                } else {
                    1
                }
            }
        }
    }

    /// Number of consecutive concealed frames currently active in PLC.
    #[inline]
    pub const fn plc_loss_streak(&self) -> u32 {
        self.plc_loss_streak
    }

    /// Reset encoder/decoder streaming state without changing configuration.
    pub fn reset_state(&mut self) {
        self.enc_lo_prev1 = [0.0; 2];
        self.enc_lo_prev2 = [0.0; 2];
        self.enc_initialized = false;
        self.silent_samples = 0;
        self.dtx_active = false;
        self.dtx_refresh_samples = 0;
        self.dtx_should_tx_sid = false;
        self.prev_lbrr_len = 0;
        self.hist_write = 0;
        self.hist_filled = 0;
        self.plc_loss_streak = 0;
        self.plc_needs_recovery_xfade = false;
    }

    /// Choose primary low-band bit depth according to configured bitrate and frame duration.
    #[inline]
    fn choose_lo_bits(&self, hi_active: bool) -> u8 {
        if self.config.bitrate_kbps <= 64 {
            2
        } else if self.config.bitrate_kbps < 96
            || (self.config.frame_duration == AudioFrameDuration::Ms10
                && self.is_inband_fec_active()
                && hi_active)
        {
            3
        } else {
            4
        }
    }

    /// Encode `self.lo_l[..n_lo]` and `self.lo_r[..n_lo]` into compact 2-bit LBRR FEC payload.
    fn encode_lbrr_into_scratch(
        &mut self,
        duration: AudioFrameDuration,
        seed_p1: [i16; 2],
        seed_p2: [i16; 2],
    ) -> Result<usize, AudioError> {
        let n_lo = samples_per_channel(duration) / 2;
        let blk_len = subband_block_len(duration);
        let num_blocks = n_lo / blk_len;

        let out = &mut self.next_lbrr_scratch;
        out[0] = MAGIC_FRAME_BASE | (duration as u8);
        out[1] = bits_to_code(2) << FRAME_FLAG_LO_BITS_SHIFT;
        out[2..4].copy_from_slice(&seed_p1[0].to_le_bytes());
        out[4..6].copy_from_slice(&seed_p2[0].to_le_bytes());
        out[6..8].copy_from_slice(&seed_p1[1].to_le_bytes());
        out[8..10].copy_from_slice(&seed_p2[1].to_le_bytes());

        let mut cursor = 10usize;
        let mut p1_l = decode_seed_i16(seed_p1[0]);
        let mut p2_l = decode_seed_i16(seed_p2[0]);
        let mut p1_r = decode_seed_i16(seed_p1[1]);
        let mut p2_r = decode_seed_i16(seed_p2[1]);

        let mut rec_tmp = [0.0f32; 40];
        for b in 0..num_blocks {
            let start = b * blk_len;
            let end = start + blk_len;
            let w_l = encode_dpcm_block(
                &self.lo_l[start..end],
                2,
                &mut p1_l,
                &mut p2_l,
                &mut rec_tmp[..blk_len],
                &mut self.sym_scratch,
                &mut out[cursor..],
            )?;
            cursor += w_l;

            let w_r = encode_dpcm_block(
                &self.lo_r[start..end],
                2,
                &mut p1_r,
                &mut p2_r,
                &mut rec_tmp[..blk_len],
                &mut self.sym_scratch,
                &mut out[cursor..],
            )?;
            cursor += w_r;
        }
        Ok(cursor)
    }

    /// Decode a single frame (either primary or embedded LBRR) into `out_pcm`.
    /// Returns `(interleaved_samples_written, bytes_consumed)`.
    fn decode_subband_payload(
        &mut self,
        packet: &[u8],
        out_pcm: &mut [f32],
    ) -> Result<(usize, usize), AudioError> {
        if packet.len() < 10 || (packet[0] & MAGIC_MASK) != MAGIC_FRAME_BASE {
            return Err(AudioError::Opus("invalid audio frame header".to_string()));
        }
        let duration = duration_from_code(packet[0])
            .ok_or_else(|| AudioError::Opus("unknown audio frame duration code".to_string()))?;
        let n_ch = samples_per_channel(duration);
        let n_interleaved = n_ch * AUDIO_CHANNELS as usize;
        if out_pcm.len() < n_interleaved {
            return Err(AudioError::BufferError);
        }

        let flags = packet[1];
        let has_hi = (flags & FRAME_FLAG_HAS_HI) != 0;
        let seed_p1_l = decode_seed_i16(i16::from_le_bytes([packet[2], packet[3]]));
        let seed_p2_l = decode_seed_i16(i16::from_le_bytes([packet[4], packet[5]]));
        let seed_p1_r = decode_seed_i16(i16::from_le_bytes([packet[6], packet[7]]));
        let seed_p2_r = decode_seed_i16(i16::from_le_bytes([packet[8], packet[9]]));

        let n_lo = n_ch / 2;
        let blk_len = subband_block_len(duration);
        let num_blocks = n_lo / blk_len;

        let mut cursor = 10usize;
        let mut p1_l = seed_p1_l;
        let mut p2_l = seed_p2_l;
        let mut p1_r = seed_p1_r;
        let mut p2_r = seed_p2_r;

        for b in 0..num_blocks {
            let start = b * blk_len;
            let end = start + blk_len;
            let c_l = decode_dpcm_block(
                &packet[cursor..],
                blk_len,
                &mut p1_l,
                &mut p2_l,
                &mut self.lo_rec_l[start..end],
                &mut self.sym_scratch,
            )?;
            cursor += c_l;

            let c_r = decode_dpcm_block(
                &packet[cursor..],
                blk_len,
                &mut p1_r,
                &mut p2_r,
                &mut self.lo_rec_r[start..end],
                &mut self.sym_scratch,
            )?;
            cursor += c_r;
        }

        // Reconstruct high-band prediction from low-band via inverse lifting.
        predict_hi_from_lo(
            &self.lo_rec_l[..n_lo],
            seed_p1_l,
            &mut self.hi_pred_l[..n_lo],
        );
        predict_hi_from_lo(
            &self.lo_rec_r[..n_lo],
            seed_p1_r,
            &mut self.hi_pred_r[..n_lo],
        );

        for k in 0..n_lo {
            self.hi_res_l[k] = 0.0;
            self.hi_res_r[k] = 0.0;
        }

        if has_hi {
            if cursor + 2 > packet.len() {
                return Err(AudioError::BufferError);
            }
            let active_mask = u16::from_le_bytes([packet[cursor], packet[cursor + 1]]);
            cursor += 2;

            for b in 0..num_blocks {
                let start = b * blk_len;
                let end = start + blk_len;
                if (active_mask & (1u16 << b)) != 0 {
                    let c_l = decode_hi_block(
                        &packet[cursor..],
                        blk_len,
                        &mut self.hi_res_l[start..end],
                        &mut self.sym_scratch,
                    )?;
                    cursor += c_l;
                }
                if (active_mask & (1u16 << (b + 8))) != 0 {
                    let c_r = decode_hi_block(
                        &packet[cursor..],
                        blk_len,
                        &mut self.hi_res_r[start..end],
                        &mut self.sym_scratch,
                    )?;
                    cursor += c_r;
                }
            }
        }

        // Exact inverse Haar lifting -> interleaved stereo 48 kHz f32 PCM.
        for k in 0..n_lo {
            let hi_l = self.hi_pred_l[k] + self.hi_res_l[k];
            let hi_r = self.hi_pred_r[k] + self.hi_res_r[k];
            let l0 = (self.lo_rec_l[k] + hi_l).clamp(-1.0, 1.0);
            let l1 = (self.lo_rec_l[k] - hi_l).clamp(-1.0, 1.0);
            let r0 = (self.lo_rec_r[k] + hi_r).clamp(-1.0, 1.0);
            let r1 = (self.lo_rec_r[k] - hi_r).clamp(-1.0, 1.0);

            let base = k * 4;
            out_pcm[base] = l0;
            out_pcm[base + 1] = r0;
            out_pcm[base + 2] = l1;
            out_pcm[base + 3] = r1;
        }

        Ok((n_interleaved, cursor))
    }

    /// Decode a 2-byte DTX comfort-noise frame into `out_pcm`.
    fn decode_dtx_frame(&mut self, packet: &[u8], out_pcm: &mut [f32]) -> Result<usize, AudioError> {
        let duration = duration_from_code(packet[0])
            .ok_or_else(|| AudioError::Opus("invalid DTX duration code".to_string()))?;
        let n_ch = samples_per_channel(duration);
        let n_interleaved = n_ch * AUDIO_CHANNELS as usize;
        if out_pcm.len() < n_interleaved {
            return Err(AudioError::BufferError);
        }

        let level = packet[1];
        if level == 0 {
            for s in out_pcm.iter_mut().take(n_interleaved) {
                *s = 0.0;
            }
        } else {
            // Very gentle comfort noise floor capped below DTX silence threshold.
            let amp = (level as f32 / 255.0) * 1.0e-4;
            for s in out_pcm.iter_mut().take(n_interleaved) {
                // Xorshift32 zero-alloc deterministic PRNG.
                let mut x = self.cng_rng;
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                self.cng_rng = x;
                let unit = (x as f32 / u32::MAX as f32) * 2.0 - 1.0;
                *s = unit * amp;
            }
        }
        self.push_decoder_history(&out_pcm[..n_interleaved]);
        self.plc_loss_streak = 0;
        self.plc_needs_recovery_xfade = false;
        Ok(n_interleaved)
    }

    /// Push interleaved stereo PCM into the fixed PLC history ring buffer.
    fn push_decoder_history(&mut self, interleaved: &[f32]) {
        let frames = interleaved.len() / 2;
        for i in 0..frames {
            let idx = self.hist_write;
            self.hist_l[idx] = interleaved[i * 2];
            self.hist_r[idx] = interleaved[i * 2 + 1];
            self.hist_write = (idx + 1) & PLC_HIST_MASK;
        }
        self.hist_filled = (self.hist_filled + frames).min(PLC_HIST_CAP);
    }

    /// Apply a 1 ms raised-cosine crossfade from the previous PLC tail into newly decoded audio.
    fn apply_recovery_xfade(&mut self, out_pcm: &mut [f32]) {
        if !self.plc_needs_recovery_xfade {
            return;
        }
        let frames = (out_pcm.len() / 2).min(PLC_RECOVERY_XFADE);
        let denom = frames as f32;
        for i in 0..frames {
            let w = 0.5 * (1.0 - (core::f32::consts::PI * (i as f32 + 0.5) / denom).cos());
            out_pcm[i * 2] = (1.0 - w) * self.plc_tail_l[i] + w * out_pcm[i * 2];
            out_pcm[i * 2 + 1] = (1.0 - w) * self.plc_tail_r[i] + w * out_pcm[i * 2 + 1];
        }
        self.plc_needs_recovery_xfade = false;
    }

    /// Read sample from `age` frames ago (`age = 1` is the latest sample).
    #[inline]
    fn hist_mono(&self, age: usize) -> f32 {
        let idx = self.hist_write.wrapping_sub(age) & PLC_HIST_MASK;
        0.5 * (self.hist_l[idx] + self.hist_r[idx])
    }

    /// Estimate fundamental pitch period in `[PLC_MIN_PITCH ..= max_pitch]` via normalized correlation.
    fn estimate_plc_pitch(&self) -> usize {
        let max_lag = PLC_MAX_PITCH.min(self.hist_filled / 2);
        if max_lag <= PLC_MIN_PITCH {
            return PLC_MIN_PITCH;
        }
        let win = 240usize.min(self.hist_filled - max_lag);
        if win < 32 {
            return PLC_MIN_PITCH;
        }

        let mut energy_ref = 0.0f32;
        for k in 1..=win {
            let v = self.hist_mono(k);
            energy_ref += v * v;
        }
        if energy_ref < 1.0e-10 {
            return 120;
        }

        let mut best_lag = 120usize.clamp(PLC_MIN_PITCH, max_lag);
        let mut best_ncc = -2.0f32;

        // Coarse pass (step 2).
        let mut lag = PLC_MIN_PITCH;
        while lag <= max_lag {
            let mut dot = 0.0f32;
            let mut energy_cand = 0.0f32;
            for k in 1..=win {
                let a = self.hist_mono(k);
                let b = self.hist_mono(k + lag);
                dot += a * b;
                energy_cand += b * b;
            }
            let denom = (energy_ref * energy_cand).sqrt();
            let ncc = if denom > 1.0e-10 { dot / denom } else { -1.0 };
            if ncc > best_ncc {
                best_ncc = ncc;
                best_lag = lag;
            }
            lag += 2;
        }

        // Fine pass (+/- 2 samples around coarse peak).
        let fine_lo = best_lag.saturating_sub(2).max(PLC_MIN_PITCH);
        let fine_hi = (best_lag + 2).min(max_lag);
        for candidate in fine_lo..=fine_hi {
            let mut dot = 0.0f32;
            let mut energy_cand = 0.0f32;
            for k in 1..=win {
                let a = self.hist_mono(k);
                let b = self.hist_mono(k + candidate);
                dot += a * b;
                energy_cand += b * b;
            }
            let denom = (energy_ref * energy_cand).sqrt();
            let ncc = if denom > 1.0e-10 { dot / denom } else { -1.0 };
            if ncc > best_ncc {
                best_ncc = ncc;
                best_lag = candidate;
            }
        }

        best_lag
    }

    /// Pitch-synchronous overlap-add waveform-extrapolation PLC with progressive fade-out.
    fn conceal_lost_frame(&mut self, out_pcm: &mut [f32]) -> Result<usize, AudioError> {
        let n_ch = samples_per_channel(self.config.frame_duration);
        let n_interleaved = n_ch * AUDIO_CHANNELS as usize;
        if out_pcm.len() < n_interleaved {
            return Err(AudioError::BufferError);
        }

        self.plc_loss_streak = self.plc_loss_streak.saturating_add(1);

        if self.hist_filled < PLC_MIN_PITCH * 2 {
            for s in out_pcm.iter_mut().take(n_interleaved) {
                *s = 0.0;
            }
            return Ok(n_interleaved);
        }

        if self.plc_loss_streak == 1 {
            let period = self.estimate_plc_pitch();
            let ola_len = (period / 4).clamp(16, PLC_MAX_OLA).min(period);
            self.plc_period = period;
            self.plc_phase = 0;
            self.plc_ola_len = ola_len;

            // Capture the latest complete pitch cycle [hist_write - period .. hist_write).
            for i in 0..period {
                let age = period - i;
                let idx = self.hist_write.wrapping_sub(age) & PLC_HIST_MASK;
                self.plc_cycle_l[i] = self.hist_l[idx];
                self.plc_cycle_r[i] = self.hist_r[idx];
            }
            // Capture the tail immediately preceding that cycle for smooth OLA at wrap-around.
            for i in 0..ola_len {
                let age = period + ola_len - i;
                let idx = self.hist_write.wrapping_sub(age) & PLC_HIST_MASK;
                self.plc_ola_l[i] = self.hist_l[idx];
                self.plc_ola_r[i] = self.hist_r[idx];
            }
        }

        let (g_start, g_end) = match self.plc_loss_streak {
            1 => (1.00f32, 0.85f32),
            2 => (0.85f32, 0.58f32),
            3 => (0.58f32, 0.32f32),
            4 => (0.32f32, 0.14f32),
            5 => (0.14f32, 0.03f32),
            _ => (0.00f32, 0.00f32),
        };

        let period = self.plc_period.max(PLC_MIN_PITCH);
        let ola_len = self.plc_ola_len;
        let denom_n = n_ch as f32;
        let denom_ola = ola_len.max(1) as f32;

        for i in 0..n_ch {
            let phase = self.plc_phase;
            let mut l = self.plc_cycle_l[phase];
            let mut r = self.plc_cycle_r[phase];

            // Smooth raised-cosine OLA across the first `ola_len` samples of each repeated cycle.
            if phase < ola_len && (self.plc_loss_streak > 1 || i >= period) {
                let w = 0.5 * (1.0 - (core::f32::consts::PI * (phase as f32 + 0.5) / denom_ola).cos());
                l = (1.0 - w) * self.plc_ola_l[phase] + w * l;
                r = (1.0 - w) * self.plc_ola_r[phase] + w * r;
            }

            let gain = g_start + (g_end - g_start) * ((i as f32 + 0.5) / denom_n);
            out_pcm[i * 2] = (l * gain).clamp(-1.0, 1.0);
            out_pcm[i * 2 + 1] = (r * gain).clamp(-1.0, 1.0);

            self.plc_phase += 1;
            if self.plc_phase >= period {
                self.plc_phase = 0;
            }
        }

        // Save tail for click-free crossfade when the next valid packet arrives.
        let tail_start = n_ch.saturating_sub(PLC_RECOVERY_XFADE);
        let tail_len = n_ch - tail_start;
        for i in 0..tail_len {
            self.plc_tail_l[i] = out_pcm[(tail_start + i) * 2];
            self.plc_tail_r[i] = out_pcm[(tail_start + i) * 2 + 1];
        }
        self.plc_needs_recovery_xfade = true;

        Ok(n_interleaved)
    }
}

impl Default for LowDelayAudioCodec {
    fn default() -> Self {
        Self::new(AudioStreamConfig::default()).expect("default AudioStreamConfig is valid")
    }
}

impl OpusStreamCodec for LowDelayAudioCodec {
    fn configure(&mut self, config: &AudioStreamConfig) -> Result<(), AudioError> {
        if config.sample_rate != AUDIO_SAMPLE_RATE_HZ {
            return Err(AudioError::Opus(format!(
                "unsupported sample rate {} Hz (expected {} Hz)",
                config.sample_rate, AUDIO_SAMPLE_RATE_HZ
            )));
        }
        if config.channels != AUDIO_CHANNELS {
            return Err(AudioError::Opus(format!(
                "unsupported channel count {} (expected {})",
                config.channels, AUDIO_CHANNELS
            )));
        }
        if !(16..=510).contains(&config.bitrate_kbps) {
            return Err(AudioError::Opus(format!(
                "bitrate {} kbps out of valid range 16..=510",
                config.bitrate_kbps
            )));
        }
        let duration_changed = self.config.frame_duration != config.frame_duration;
        self.config = *config;
        if duration_changed {
            self.prev_lbrr_len = 0;
        }
        Ok(())
    }

    fn update_loss_hint(&mut self, packet_loss_permille: u16) -> Result<(), AudioError> {
        if packet_loss_permille > 1000 {
            return Err(AudioError::Opus(format!(
                "packet loss hint {} permille exceeds 1000",
                packet_loss_permille
            )));
        }
        self.raw_loss_permille = packet_loss_permille;
        self.effective_loss_permille = match self.path_profile {
            PathProfile::Lan { .. } => packet_loss_permille,
            PathProfile::WanP2p { .. } => packet_loss_permille.max(WAN_P2P_FLOOR_LOSS_PERMILLE),
        };
        if !self.is_inband_fec_active() {
            self.prev_lbrr_len = 0;
        }
        Ok(())
    }

    /// Encode one interleaved stereo f32 PCM frame (`240`, `480`, or `960` samples) into `out_opus`.
    /// Performs zero heap allocations.
    fn encode_f32(&mut self, pcm: &[f32], out_opus: &mut [u8]) -> Result<usize, AudioError> {
        let duration = self.config.frame_duration;
        let n_ch = samples_per_channel(duration);
        let expected_len = n_ch * AUDIO_CHANNELS as usize;
        if pcm.len() != expected_len {
            return Err(AudioError::BufferError);
        }

        // 1. Compute frame RMS energy for DTX silence detection.
        let mut energy_sum = 0.0f32;
        for &s in pcm {
            energy_sum += s * s;
        }
        let rms = (energy_sum / expected_len as f32).sqrt();

        if self.config.enable_dtx && rms < DTX_SILENCE_RMS_THRESHOLD {
            self.silent_samples = self.silent_samples.saturating_add(n_ch as u32);
            if self.silent_samples >= DTX_SILENCE_THRESHOLD_SAMPLES {
                if out_opus.len() < 2 {
                    return Err(AudioError::BufferError);
                }
                let entering_dtx = !self.dtx_active;
                self.dtx_active = true;
                if entering_dtx {
                    self.dtx_refresh_samples = 0;
                    self.dtx_should_tx_sid = true;
                } else {
                    self.dtx_refresh_samples = self.dtx_refresh_samples.saturating_add(n_ch as u32);
                    if self.dtx_refresh_samples >= DTX_SILENCE_THRESHOLD_SAMPLES {
                        self.dtx_refresh_samples = 0;
                        self.dtx_should_tx_sid = true;
                    } else {
                        self.dtx_should_tx_sid = false;
                    }
                }

                let cng_level = ((rms / DTX_SILENCE_RMS_THRESHOLD).clamp(0.0, 1.0) * 255.0) as u8;
                out_opus[0] = MAGIC_DTX_BASE | (duration as u8);
                out_opus[1] = cng_level;

                // Cache 2B DTX frame as previous LBRR only when In-Band FEC is active.
                if self.is_inband_fec_active() {
                    self.prev_lbrr_buf[0] = out_opus[0];
                    self.prev_lbrr_buf[1] = out_opus[1];
                    self.prev_lbrr_len = 2;
                } else {
                    self.prev_lbrr_len = 0;
                }

                self.enc_lo_prev1 = [0.0; 2];
                self.enc_lo_prev2 = [0.0; 2];
                return Ok(2);
            }
        } else {
            self.silent_samples = 0;
            self.dtx_active = false;
            self.dtx_refresh_samples = 0;
            self.dtx_should_tx_sid = false;
        }

        // 2. Forward 2-band Haar analysis (zero lookahead).
        let n_lo = n_ch / 2;
        for k in 0..n_lo {
            let base = k * 4;
            let l0 = pcm[base];
            let r0 = pcm[base + 1];
            let l1 = pcm[base + 2];
            let r1 = pcm[base + 3];
            self.lo_l[k] = 0.5 * (l0 + l1);
            self.hi_l[k] = 0.5 * (l0 - l1);
            self.lo_r[k] = 0.5 * (r0 + r1);
            self.hi_r[k] = 0.5 * (r0 - r1);
        }

        if !self.enc_initialized {
            self.enc_lo_prev1 = [self.lo_l[0], self.lo_r[0]];
            self.enc_lo_prev2 = [self.lo_l[0], self.lo_r[0]];
            self.enc_initialized = true;
        }

        let seed_p1 = [
            encode_seed_i16(self.enc_lo_prev1[0]),
            encode_seed_i16(self.enc_lo_prev1[1]),
        ];
        let seed_p2 = [
            encode_seed_i16(self.enc_lo_prev2[0]),
            encode_seed_i16(self.enc_lo_prev2[1]),
        ];

        // 3. Preliminary check for high-band activity to select optimal bit budget.
        let seed_p1_l_f = decode_seed_i16(seed_p1[0]);
        let seed_p1_r_f = decode_seed_i16(seed_p1[1]);
        predict_hi_from_lo(&self.lo_l[..n_lo], seed_p1_l_f, &mut self.hi_pred_l[..n_lo]);
        predict_hi_from_lo(&self.lo_r[..n_lo], seed_p1_r_f, &mut self.hi_pred_r[..n_lo]);

        let mut max_hi_res_est = 0.0f32;
        for k in 0..n_lo {
            let el = (self.hi_l[k] - self.hi_pred_l[k]).abs();
            let er = (self.hi_r[k] - self.hi_pred_r[k]).abs();
            max_hi_res_est = max_hi_res_est.max(el).max(er);
        }
        let hi_likely_active = max_hi_res_est > 1.5e-3;
        let lo_bits = self.choose_lo_bits(hi_likely_active);

        if out_opus.len() < 10 {
            return Err(AudioError::BufferError);
        }

        // Write frame header placeholder + Q14 predictor seeds.
        out_opus[0] = MAGIC_FRAME_BASE | (duration as u8);
        out_opus[1] = bits_to_code(lo_bits) << FRAME_FLAG_LO_BITS_SHIFT;
        out_opus[2..4].copy_from_slice(&seed_p1[0].to_le_bytes());
        out_opus[4..6].copy_from_slice(&seed_p2[0].to_le_bytes());
        out_opus[6..8].copy_from_slice(&seed_p1[1].to_le_bytes());
        out_opus[8..10].copy_from_slice(&seed_p2[1].to_le_bytes());

        let blk_len = subband_block_len(duration);
        let num_blocks = n_lo / blk_len;
        let mut cursor = 10usize;

        let mut p1_l = seed_p1_l_f;
        let mut p2_l = decode_seed_i16(seed_p2[0]);
        let mut p1_r = seed_p1_r_f;
        let mut p2_r = decode_seed_i16(seed_p2[1]);

        // 4. Encode low-band blocks with closed-loop 2nd-order DPCM.
        for b in 0..num_blocks {
            let start = b * blk_len;
            let end = start + blk_len;
            let w_l = encode_dpcm_block(
                &self.lo_l[start..end],
                lo_bits,
                &mut p1_l,
                &mut p2_l,
                &mut self.lo_rec_l[start..end],
                &mut self.sym_scratch,
                &mut out_opus[cursor..],
            )?;
            cursor += w_l;

            let w_r = encode_dpcm_block(
                &self.lo_r[start..end],
                lo_bits,
                &mut p1_r,
                &mut p2_r,
                &mut self.lo_rec_r[start..end],
                &mut self.sym_scratch,
                &mut out_opus[cursor..],
            )?;
            cursor += w_r;
        }

        // Update encoder predictor seed history from reconstructed low-band tail.
        self.enc_lo_prev1 = [self.lo_rec_l[n_lo - 1], self.lo_rec_r[n_lo - 1]];
        self.enc_lo_prev2 = [self.lo_rec_l[n_lo - 2], self.lo_rec_r[n_lo - 2]];

        // 5. Compute exact high-band lifting residual from reconstructed low-band.
        predict_hi_from_lo(
            &self.lo_rec_l[..n_lo],
            seed_p1_l_f,
            &mut self.hi_pred_l[..n_lo],
        );
        predict_hi_from_lo(
            &self.lo_rec_r[..n_lo],
            seed_p1_r_f,
            &mut self.hi_pred_r[..n_lo],
        );

        let mut active_mask = 0u16;
        for b in 0..num_blocks {
            let start = b * blk_len;
            let end = start + blk_len;
            let mut max_l = 0.0f32;
            let mut max_r = 0.0f32;
            for k in start..end {
                let rl = self.hi_l[k] - self.hi_pred_l[k];
                let rr = self.hi_r[k] - self.hi_pred_r[k];
                self.hi_res_l[k] = rl;
                self.hi_res_r[k] = rr;
                max_l = max_l.max(rl.abs());
                max_r = max_r.max(rr.abs());
            }
            if max_l > 1.5e-3 {
                active_mask |= 1u16 << b;
            }
            if max_r > 1.5e-3 {
                active_mask |= 1u16 << (b + 8);
            }
        }

        if active_mask != 0 {
            if cursor + 2 > out_opus.len() {
                return Err(AudioError::BufferError);
            }
            out_opus[1] |= FRAME_FLAG_HAS_HI;
            out_opus[cursor..cursor + 2].copy_from_slice(&active_mask.to_le_bytes());
            cursor += 2;

            for b in 0..num_blocks {
                let start = b * blk_len;
                let end = start + blk_len;
                if (active_mask & (1u16 << b)) != 0 {
                    let w_l = encode_hi_block(
                        &self.hi_res_l[start..end],
                        &mut self.sym_scratch,
                        &mut out_opus[cursor..],
                    )?;
                    cursor += w_l;
                }
                if (active_mask & (1u16 << (b + 8))) != 0 {
                    let w_r = encode_hi_block(
                        &self.hi_res_r[start..end],
                        &mut self.sym_scratch,
                        &mut out_opus[cursor..],
                    )?;
                    cursor += w_r;
                }
            }
        }

        // 6. Attach embedded In-Band FEC (LBRR of previous frame) ONLY when active:
        //    skipped on zero-loss LAN for minimal wire overhead; enabled on WanP2p (>=50 permille
        //    floor) or when packet loss > 0.
        let embed_fec = self.is_inband_fec_active();
        if embed_fec && self.prev_lbrr_len > 0 {
            let fec_len = self.prev_lbrr_len;
            if cursor + 2 + fec_len > out_opus.len() {
                return Err(AudioError::BufferError);
            }
            out_opus[1] |= FRAME_FLAG_HAS_FEC;
            out_opus[cursor..cursor + 2].copy_from_slice(&(fec_len as u16).to_le_bytes());
            cursor += 2;
            out_opus[cursor..cursor + fec_len].copy_from_slice(&self.prev_lbrr_buf[..fec_len]);
            cursor += fec_len;
        }

        // 7. Prepare compact LBRR of current frame for embedding into the next packet.
        if embed_fec {
            let next_len = self.encode_lbrr_into_scratch(duration, seed_p1, seed_p2)?;
            self.prev_lbrr_buf[..next_len].copy_from_slice(&self.next_lbrr_scratch[..next_len]);
            self.prev_lbrr_len = next_len;
        } else {
            self.prev_lbrr_len = 0;
        }

        Ok(cursor)
    }

    /// Decode an encoded audio packet (or synthesize PLC when `opus_packet == None`) into
    /// interleaved stereo 48 kHz f32 PCM. Returns total interleaved `f32` samples written.
    /// Performs zero heap allocations.
    fn decode_f32(
        &mut self,
        opus_packet: Option<&[u8]>,
        out_pcm: &mut [f32],
        decode_fec: bool,
    ) -> Result<usize, AudioError> {
        let Some(packet) = opus_packet else {
            return self.conceal_lost_frame(out_pcm);
        };

        if packet.is_empty() {
            return self.conceal_lost_frame(out_pcm);
        }

        // 2-byte DTX comfort-noise frame.
        if is_dtx_frame(packet) {
            return self.decode_dtx_frame(packet, out_pcm);
        }

        if decode_fec {
            if !has_embedded_fec(packet) {
                return self.conceal_lost_frame(out_pcm);
            }
            // Locate embedded LBRR FEC slice right after primary subband payload.
            // Decode primary bounds via scratch pass or fast structural skip.
            let fec_slice = extract_embedded_fec_slice(packet)?;
            let written = if is_dtx_frame(fec_slice) {
                self.decode_dtx_frame(fec_slice, out_pcm)?
            } else {
                let (n_written, _) = self.decode_subband_payload(fec_slice, out_pcm)?;
                self.apply_recovery_xfade(&mut out_pcm[..n_written]);
                self.push_decoder_history(&out_pcm[..n_written]);
                self.plc_loss_streak = 0;
                n_written
            };
            return Ok(written);
        }

        let (n_written, _) = self.decode_subband_payload(packet, out_pcm)?;
        self.apply_recovery_xfade(&mut out_pcm[..n_written]);
        self.push_decoder_history(&out_pcm[..n_written]);
        self.plc_loss_streak = 0;
        Ok(n_written)
    }
}

/// Skip the primary subband payload in `packet` to borrow the embedded `[u16 len + fec_bytes]`
/// slice with zero heap allocation and zero redundant DSP math.
fn extract_embedded_fec_slice(packet: &[u8]) -> Result<&[u8], AudioError> {
    if packet.len() < 12 || (packet[0] & MAGIC_MASK) != MAGIC_FRAME_BASE {
        return Err(AudioError::BufferError);
    }
    let duration = duration_from_code(packet[0])
        .ok_or_else(|| AudioError::Opus("invalid audio frame duration".to_string()))?;
    let flags = packet[1];
    if (flags & FRAME_FLAG_HAS_FEC) == 0 {
        return Err(AudioError::Opus("packet has no embedded FEC".to_string()));
    }
    let has_hi = (flags & FRAME_FLAG_HAS_HI) != 0;

    let n_lo = samples_per_channel(duration) / 2;
    let blk_len = subband_block_len(duration);
    let num_blocks = n_lo / blk_len;

    let mut cursor = 10usize;
    // Skip low-band blocks (L then R per block).
    for _ in 0..(num_blocks * 2) {
        if cursor + 2 > packet.len() {
            return Err(AudioError::BufferError);
        }
        let hdr = u16::from_le_bytes([packet[cursor], packet[cursor + 1]]);
        let q_scale = hdr & 0x03FF;
        let bits = code_to_bits(((hdr >> 12) & 0x03) as u8);
        cursor += 2;
        if bits > 0 && q_scale > 0 {
            cursor += packed_bytes_for_block(blk_len, bits);
        }
        if cursor > packet.len() {
            return Err(AudioError::BufferError);
        }
    }

    // Skip optional high-band residual blocks.
    if has_hi {
        if cursor + 2 > packet.len() {
            return Err(AudioError::BufferError);
        }
        let active_mask = u16::from_le_bytes([packet[cursor], packet[cursor + 1]]);
        cursor += 2;
        let hi_blk_bytes = 2 + packed_bytes_for_block(blk_len, 2);
        let active_count = active_mask.count_ones() as usize;
        cursor += active_count * hi_blk_bytes;
        if cursor > packet.len() {
            return Err(AudioError::BufferError);
        }
    }

    if cursor + 2 > packet.len() {
        return Err(AudioError::BufferError);
    }
    let fec_len = u16::from_le_bytes([packet[cursor], packet[cursor + 1]]) as usize;
    cursor += 2;
    if cursor + fec_len > packet.len() {
        return Err(AudioError::BufferError);
    }
    Ok(&packet[cursor..cursor + fec_len])
}
