use crate::contract::{AudioError, AudioFrameDuration};
use zb_proto::{AudioPacketHeader, PACKET_MAX_PAYLOAD_BYTES};

/// Fixed wire size of `AudioPacketHeader` in bytes.
pub const AUDIO_PACKET_HEADER_BYTES: usize = 16;

/// Maximum number of packet-level redundant previous frames (`red_cnt = 0..=2`).
pub const MAX_RED_COUNT: usize = 2;

/// Maximum size of a single encoded audio frame cached by `AudioPacketizer`.
pub const MAX_SINGLE_CODED_FRAME_BYTES: usize = 640;

/// Codec flag bits carried in `AudioPacketHeader::codec_flags`.
pub const AUDIO_FLAG_DURATION_MASK: u8 = 0x03;
pub const AUDIO_FLAG_DTX: u8 = 0x04;
pub const AUDIO_FLAG_INBAND_FEC: u8 = 0x08;
pub const AUDIO_FLAG_STEREO: u8 = 0x10;
/// Bit 5: marks Client -> Host microphone uplink stream on bidirectional Channel `0x02`.
pub const AUDIO_FLAG_MIC_UPLINK: u8 = 0x20;

/// Build `AudioPacketHeader::codec_flags` from stream properties (downlink speaker default).
#[inline]
pub const fn build_audio_codec_flags(
    duration: AudioFrameDuration,
    is_dtx: bool,
    has_inband_fec: bool,
    is_stereo: bool,
) -> u8 {
    build_audio_codec_flags_ex(duration, is_dtx, has_inband_fec, is_stereo, false)
}

/// Build `AudioPacketHeader::codec_flags` including bidirectional `AUDIO_FLAG_MIC_UPLINK`.
#[inline]
pub const fn build_audio_codec_flags_ex(
    duration: AudioFrameDuration,
    is_dtx: bool,
    has_inband_fec: bool,
    is_stereo: bool,
    is_mic_uplink: bool,
) -> u8 {
    let mut flags = (duration as u8) & AUDIO_FLAG_DURATION_MASK;
    if is_dtx {
        flags |= AUDIO_FLAG_DTX;
    }
    if has_inband_fec {
        flags |= AUDIO_FLAG_INBAND_FEC;
    }
    if is_stereo {
        flags |= AUDIO_FLAG_STEREO;
    }
    if is_mic_uplink {
        flags |= AUDIO_FLAG_MIC_UPLINK;
    }
    flags
}

/// Returns `true` when `codec_flags` marks a Client -> Host microphone uplink packet.
#[inline]
pub const fn is_mic_uplink_flags(codec_flags: u8) -> bool {
    (codec_flags & AUDIO_FLAG_MIC_UPLINK) != 0
}

/// Extract `AudioFrameDuration` from `AudioPacketHeader::codec_flags`.
#[inline]
pub const fn parse_duration_from_flags(codec_flags: u8) -> Option<AudioFrameDuration> {
    match codec_flags & AUDIO_FLAG_DURATION_MASK {
        0 => Some(AudioFrameDuration::Ms2_5),
        1 => Some(AudioFrameDuration::Ms5),
        2 => Some(AudioFrameDuration::Ms10),
        _ => None,
    }
}

/// Serialize a 16-byte little-endian `AudioPacketHeader` into `out` without allocation.
#[inline]
pub fn encode_audio_header(
    header: &AudioPacketHeader,
    out: &mut [u8],
) -> Result<usize, AudioError> {
    if out.len() < AUDIO_PACKET_HEADER_BYTES {
        return Err(AudioError::BufferError);
    }
    out[0..8].copy_from_slice(&header.capture_ts_us.to_le_bytes());
    out[8..12].copy_from_slice(&header.frame_seq.to_le_bytes());
    out[12..14].copy_from_slice(&header.payload_len.to_le_bytes());
    out[14] = header.codec_flags;
    out[15] = header.red_cnt;
    Ok(AUDIO_PACKET_HEADER_BYTES)
}

/// Deserialize a 16-byte little-endian `AudioPacketHeader` from `input` without allocation.
#[inline]
pub fn decode_audio_header(input: &[u8]) -> Result<AudioPacketHeader, AudioError> {
    if input.len() < AUDIO_PACKET_HEADER_BYTES {
        return Err(AudioError::BufferError);
    }
    let capture_ts_us = u64::from_le_bytes([
        input[0], input[1], input[2], input[3], input[4], input[5], input[6], input[7],
    ]);
    let frame_seq = u32::from_le_bytes([input[8], input[9], input[10], input[11]]);
    let payload_len = u16::from_le_bytes([input[12], input[13]]);
    let codec_flags = input[14];
    let red_cnt = input[15];
    Ok(AudioPacketHeader {
        capture_ts_us,
        frame_seq,
        payload_len,
        codec_flags,
        red_cnt,
    })
}

/// Zero-allocation parsed view of a `0x02` audio packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedAudioPacket<'a> {
    pub header: AudioPacketHeader,
    pub primary: &'a [u8],
    redundant: [&'a [u8]; MAX_RED_COUNT],
    redundant_count: usize,
}

impl<'a> ParsedAudioPacket<'a> {
    /// Number of redundant previous frames attached to this packet (`0..=2`).
    #[inline]
    pub const fn redundant_count(&self) -> usize {
        self.redundant_count
    }

    /// Borrow the `index`-th redundant frame (`0` is `frame_seq - 1`, `1` is `frame_seq - 2`).
    #[inline]
    pub fn redundant_frame(&self, index: usize) -> Option<&'a [u8]> {
        if index < self.redundant_count {
            Some(self.redundant[index])
        } else {
            None
        }
    }
}

/// Pack `AudioPacketHeader` (16B) + `primary` frame + `redundant` frames (`[u16 len + bytes]`)
/// directly into `out` with zero heap allocation.
pub fn pack_audio_packet(
    header: &AudioPacketHeader,
    primary: &[u8],
    redundant: &[&[u8]],
    out: &mut [u8],
) -> Result<usize, AudioError> {
    if redundant.len() > MAX_RED_COUNT {
        return Err(AudioError::Opus(
            "redundant frame count exceeds maximum of 2".to_string(),
        ));
    }
    if header.red_cnt as usize != redundant.len() {
        return Err(AudioError::Opus(
            "header.red_cnt does not match redundant slice count".to_string(),
        ));
    }
    if header.payload_len as usize != primary.len() {
        return Err(AudioError::Opus(
            "header.payload_len does not match primary frame length".to_string(),
        ));
    }

    let mut total_len = AUDIO_PACKET_HEADER_BYTES
        .checked_add(primary.len())
        .ok_or(AudioError::BufferError)?;
    for red in redundant {
        if red.len() > u16::MAX as usize {
            return Err(AudioError::BufferError);
        }
        total_len = total_len
            .checked_add(2 + red.len())
            .ok_or(AudioError::BufferError)?;
    }

    if total_len > PACKET_MAX_PAYLOAD_BYTES || total_len > out.len() {
        return Err(AudioError::BufferError);
    }

    let mut cursor = encode_audio_header(header, out)?;
    out[cursor..cursor + primary.len()].copy_from_slice(primary);
    cursor += primary.len();

    for red in redundant {
        let rlen = red.len() as u16;
        out[cursor..cursor + 2].copy_from_slice(&rlen.to_le_bytes());
        cursor += 2;
        out[cursor..cursor + red.len()].copy_from_slice(red);
        cursor += red.len();
    }

    Ok(cursor)
}

/// Parse a `0x02` audio packet into its header, primary payload, and up to 2 redundant frames
/// without heap allocation.
pub fn unpack_audio_packet(packet: &[u8]) -> Result<ParsedAudioPacket<'_>, AudioError> {
    if packet.len() > PACKET_MAX_PAYLOAD_BYTES {
        return Err(AudioError::BufferError);
    }
    let header = decode_audio_header(packet)?;
    let red_cnt = header.red_cnt as usize;
    if red_cnt > MAX_RED_COUNT {
        return Err(AudioError::Opus(
            "audio packet red_cnt exceeds maximum of 2".to_string(),
        ));
    }

    let primary_len = header.payload_len as usize;
    let mut cursor = AUDIO_PACKET_HEADER_BYTES;
    if cursor + primary_len > packet.len() {
        return Err(AudioError::BufferError);
    }
    let primary = &packet[cursor..cursor + primary_len];
    cursor += primary_len;

    let mut redundant: [&[u8]; MAX_RED_COUNT] = [&[]; MAX_RED_COUNT];
    for slot in redundant.iter_mut().take(red_cnt) {
        if cursor + 2 > packet.len() {
            return Err(AudioError::BufferError);
        }
        let rlen = u16::from_le_bytes([packet[cursor], packet[cursor + 1]]) as usize;
        cursor += 2;
        if cursor + rlen > packet.len() {
            return Err(AudioError::BufferError);
        }
        *slot = &packet[cursor..cursor + rlen];
        cursor += rlen;
    }

    Ok(ParsedAudioPacket {
        header,
        primary,
        redundant,
        redundant_count: red_cnt,
    })
}

/// Stateful zero-allocation `0x02` audio packetizer that automatically attaches up to
/// `red_cnt` (`0..=2`) previous coded frames (`[u16 len + prev_frame_bytes]`).
#[derive(Debug, Clone)]
pub struct AudioPacketizer {
    next_seq: u32,
    red_cnt: u8,
    /// Fixed history of previous frames: index 0 is newest previous (`N-1`), index 1 is `N-2`.
    prev_frames: [[u8; MAX_SINGLE_CODED_FRAME_BYTES]; MAX_RED_COUNT],
    prev_lens: [usize; MAX_RED_COUNT],
    history_count: usize,
}

impl AudioPacketizer {
    /// Create a new packetizer with the requested redundancy count (clamped to `0..=2`).
    pub fn new(red_cnt: u8) -> Self {
        Self {
            next_seq: 0,
            red_cnt: red_cnt.min(MAX_RED_COUNT as u8),
            prev_frames: [[0u8; MAX_SINGLE_CODED_FRAME_BYTES]; MAX_RED_COUNT],
            prev_lens: [0usize; MAX_RED_COUNT],
            history_count: 0,
        }
    }

    /// Update packet-level redundancy count (`0..=2`).
    #[inline]
    pub fn set_red_count(&mut self, red_cnt: u8) {
        self.red_cnt = red_cnt.min(MAX_RED_COUNT as u8);
    }

    /// Current configured redundancy count (`0..=2`).
    #[inline]
    pub const fn red_count(&self) -> u8 {
        self.red_cnt
    }

    /// Next sequence number to be assigned.
    #[inline]
    pub const fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// Clear sequence number and redundancy history.
    pub fn reset(&mut self) {
        self.next_seq = 0;
        self.prev_lens = [0; MAX_RED_COUNT];
        self.history_count = 0;
    }

    /// Frame `primary` along with up to `self.red_cnt` previous coded frames into `out`.
    ///
    /// Performs zero heap allocations. If attaching all requested redundant frames would exceed
    /// `PACKET_MAX_PAYLOAD_BYTES` or `out.len()`, the packetizer automatically trims `red_cnt`
    /// for this packet rather than failing unless even the header + primary does not fit.
    pub fn packetize(
        &mut self,
        capture_ts_us: u64,
        codec_flags: u8,
        primary: &[u8],
        out: &mut [u8],
    ) -> Result<usize, AudioError> {
        let base_len = AUDIO_PACKET_HEADER_BYTES
            .checked_add(primary.len())
            .ok_or(AudioError::BufferError)?;
        let limit = out.len().min(PACKET_MAX_PAYLOAD_BYTES);
        if primary.len() > u16::MAX as usize || base_len > limit {
            return Err(AudioError::BufferError);
        }

        let max_red = (self.red_cnt as usize).min(self.history_count);
        let mut actual_red = 0usize;
        let mut total_len = base_len;
        for &prev_len in self.prev_lens.iter().take(max_red) {
            let entry_len = 2 + prev_len;
            if total_len + entry_len <= limit {
                total_len += entry_len;
                actual_red += 1;
            } else {
                break;
            }
        }

        let header = AudioPacketHeader {
            capture_ts_us,
            frame_seq: self.next_seq,
            payload_len: primary.len() as u16,
            codec_flags,
            red_cnt: actual_red as u8,
        };

        let mut red_slices: [&[u8]; MAX_RED_COUNT] = [&[]; MAX_RED_COUNT];
        for (i, slot) in red_slices.iter_mut().enumerate().take(actual_red) {
            *slot = &self.prev_frames[i][..self.prev_lens[i]];
        }

        let written = pack_audio_packet(&header, primary, &red_slices[..actual_red], out)?;

        // Update fixed redundancy history (shift N-1 -> N-2, store current as N-1).
        if primary.len() <= MAX_SINGLE_CODED_FRAME_BYTES {
            if self.history_count >= 1 {
                let prev0_len = self.prev_lens[0];
                let (first, second) = self.prev_frames.split_at_mut(1);
                second[0][..prev0_len].copy_from_slice(&first[0][..prev0_len]);
                self.prev_lens[1] = prev0_len;
            }
            self.prev_frames[0][..primary.len()].copy_from_slice(primary);
            self.prev_lens[0] = primary.len();
            self.history_count = (self.history_count + 1).min(MAX_RED_COUNT);
        } else {
            // Defensively clear history when an oversized synthetic frame cannot be cached,
            // so subsequent packets never emit a stale frame mislabeled as `frame_seq - 1`.
            self.prev_lens = [0; MAX_RED_COUNT];
            self.history_count = 0;
        }

        self.next_seq = self.next_seq.wrapping_add(1);
        Ok(written)
    }
}

impl Default for AudioPacketizer {
    fn default() -> Self {
        Self::new(0)
    }
}
