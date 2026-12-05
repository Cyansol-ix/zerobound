use core::mem::size_of;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use crate::contract::{
    AEAD_TAG_BYTES, AudioPacketHeader, ChannelId, ControlStreamHeader, CursorShapeMeta,
    CursorUpdateHeader, InputEventEntry, InputPacketHeader, OuterHeader, PACKET_HEADROOM_BYTES,
    PACKET_MAX_PAYLOAD_BYTES, PacketSlot, ProtoError, PunchProbePacket, TelemetrySyncPacket,
    VideoPacketHeader, ZbIpcHeader,
};

/// Maximum number of bytes produced by encoding a `u64` in unsigned LEB128 VarInt format.
pub const MAX_VARINT_LEN: usize = 10;

/// Exact byte offset inside `PacketSlot::buf` where the 12-byte [`OuterHeader`] sits
/// immediately before the 64-byte-aligned payload region `[64..1472)`.
pub const SLOT_OUTER_HEADER_OFFSET: usize = PACKET_HEADROOM_BYTES - size_of::<OuterHeader>();

// ============================================================================
// 1. VarInt (u64 Unsigned LEB128)
// ============================================================================

/// Returns the encoded byte length (`1..=10`) of `val` as an unsigned LEB128 VarInt.
#[inline]
pub const fn varint_encoded_len(mut val: u64) -> usize {
    let mut len = 1;
    while val >= 0x80 {
        val >>= 7;
        len += 1;
    }
    len
}

/// Encodes `val` as unsigned LEB128 into `dst`, returning the number of bytes written.
pub fn encode_varint(mut val: u64, dst: &mut [u8]) -> Result<usize, ProtoError> {
    let needed = varint_encoded_len(val);
    if dst.len() < needed {
        return Err(ProtoError::BufferTooSmall {
            expected: needed,
            actual: dst.len(),
        });
    }

    let mut i = 0;
    while val >= 0x80 {
        dst[i] = ((val as u8) & 0x7F) | 0x80;
        val >>= 7;
        i += 1;
    }
    dst[i] = val as u8;
    Ok(i + 1)
}

/// Decodes an unsigned LEB128 `u64` VarInt from `src`, returning `(value, bytes_consumed)`.
pub fn decode_varint(src: &[u8]) -> Result<(u64, usize), ProtoError> {
    let mut acc: u64 = 0;
    let mut shift: u32 = 0;

    for (idx, &byte) in src.iter().enumerate() {
        if idx == MAX_VARINT_LEN - 1 {
            // 10th byte can only hold bit 63 (0x00 or 0x01) and must terminate.
            if byte & 0x80 != 0 || byte > 0x01 {
                return Err(ProtoError::PayloadTooLarge {
                    len: idx + 1,
                    max: MAX_VARINT_LEN,
                });
            }
        }

        acc |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok((acc, idx + 1));
        }
        shift += 7;
    }

    Err(ProtoError::BufferTooSmall {
        expected: src.len() + 1,
        actual: src.len(),
    })
}

// ============================================================================
// 2. Generic Zero-Copy Framing / Parsing Helpers
// ============================================================================

/// Reads a `zerocopy` header by value from `buf` regardless of pointer alignment,
/// returning `(header, remaining_slice)`.
#[inline]
pub fn read_header<T: FromBytes + KnownLayout + Immutable>(
    buf: &[u8],
) -> Result<(T, &[u8]), ProtoError> {
    let expected = size_of::<T>();
    T::read_from_prefix(buf).map_err(|_| ProtoError::BufferTooSmall {
        expected,
        actual: buf.len(),
    })
}

/// Zero-copy borrows a `zerocopy` header `&T` directly from `buf` when aligned,
/// returning `(&header, remaining_slice)`.
#[inline]
pub fn ref_header<T: FromBytes + KnownLayout + Immutable>(
    buf: &[u8],
) -> Result<(&T, &[u8]), ProtoError> {
    let expected = size_of::<T>();
    T::ref_from_prefix(buf).map_err(|_| ProtoError::BufferTooSmall {
        expected,
        actual: buf.len(),
    })
}

/// Writes `hdr` into the prefix of `dst`, returning the number of bytes written (`size_of::<T>()`).
#[inline]
pub fn write_header<T: IntoBytes + Immutable>(
    hdr: &T,
    dst: &mut [u8],
) -> Result<usize, ProtoError> {
    let bytes = hdr.as_bytes();
    if dst.len() < bytes.len() {
        return Err(ProtoError::BufferTooSmall {
            expected: bytes.len(),
            actual: dst.len(),
        });
    }
    dst[..bytes.len()].copy_from_slice(bytes);
    Ok(bytes.len())
}

// ============================================================================
// 3. Wire Header & IPC Typed Codecs
// ============================================================================

/// Parses and validates a 12-byte [`OuterHeader`] (verifying known [`ChannelId`]).
#[inline]
pub fn parse_outer_header(buf: &[u8]) -> Result<(OuterHeader, &[u8]), ProtoError> {
    let (hdr, rest) = read_header::<OuterHeader>(buf)?;
    if ChannelId::from_u8(hdr.channel_type).is_none() {
        return Err(ProtoError::UnknownChannel(hdr.channel_type));
    }
    Ok((hdr, rest))
}

/// Zero-copy borrows a 12-byte [`OuterHeader`] from an aligned buffer and validates `channel_type`.
#[inline]
pub fn ref_outer_header(buf: &[u8]) -> Result<(&OuterHeader, &[u8]), ProtoError> {
    let (hdr, rest) = ref_header::<OuterHeader>(buf)?;
    if ChannelId::from_u8(hdr.channel_type).is_none() {
        return Err(ProtoError::UnknownChannel(hdr.channel_type));
    }
    Ok((hdr, rest))
}

/// Writes a 12-byte [`OuterHeader`] into `dst` after validating `channel_type`.
#[inline]
pub fn write_outer_header(hdr: &OuterHeader, dst: &mut [u8]) -> Result<usize, ProtoError> {
    if ChannelId::from_u8(hdr.channel_type).is_none() {
        return Err(ProtoError::UnknownChannel(hdr.channel_type));
    }
    write_header(hdr, dst)
}

#[inline]
pub fn parse_video_header(buf: &[u8]) -> Result<(VideoPacketHeader, &[u8]), ProtoError> {
    read_header::<VideoPacketHeader>(buf)
}

#[inline]
pub fn ref_video_header(buf: &[u8]) -> Result<(&VideoPacketHeader, &[u8]), ProtoError> {
    ref_header::<VideoPacketHeader>(buf)
}

#[inline]
pub fn write_video_header(hdr: &VideoPacketHeader, dst: &mut [u8]) -> Result<usize, ProtoError> {
    write_header(hdr, dst)
}

#[inline]
pub fn parse_audio_header(buf: &[u8]) -> Result<(AudioPacketHeader, &[u8]), ProtoError> {
    read_header::<AudioPacketHeader>(buf)
}

#[inline]
pub fn ref_audio_header(buf: &[u8]) -> Result<(&AudioPacketHeader, &[u8]), ProtoError> {
    ref_header::<AudioPacketHeader>(buf)
}

/// Parses an [`AudioPacketHeader`] and slices out the primary Opus frame (`(hdr, opus_payload, red_tail)`).
#[inline]
pub fn parse_audio_packet(buf: &[u8]) -> Result<(AudioPacketHeader, &[u8], &[u8]), ProtoError> {
    let (hdr, rest) = parse_audio_header(buf)?;
    let plen = hdr.payload_len as usize;
    if rest.len() < plen {
        return Err(ProtoError::BufferTooSmall {
            expected: plen,
            actual: rest.len(),
        });
    }
    let (payload, tail) = rest.split_at(plen);
    Ok((hdr, payload, tail))
}

#[inline]
pub fn write_audio_header(hdr: &AudioPacketHeader, dst: &mut [u8]) -> Result<usize, ProtoError> {
    write_header(hdr, dst)
}

/// Zero-allocation iterator over [`InputEventEntry`] records in a wire slice.
#[derive(Clone, Debug)]
pub struct InputEntryIter<'a> {
    buf: &'a [u8],
    remaining: usize,
}

impl Iterator for InputEntryIter<'_> {
    type Item = InputEventEntry;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let (entry, rest) = InputEventEntry::read_from_prefix(self.buf).ok()?;
        self.buf = rest;
        self.remaining -= 1;
        Some(entry)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for InputEntryIter<'_> {}

/// Parses an [`InputPacketHeader`] and returns a zero-allocation iterator over its `event_count`
/// [`InputEventEntry`] entries plus any trailing bytes.
pub fn parse_input_packet(
    buf: &[u8],
) -> Result<(InputPacketHeader, InputEntryIter<'_>, &[u8]), ProtoError> {
    let (hdr, rest) = read_header::<InputPacketHeader>(buf)?;
    let count = hdr.event_count as usize;
    let entries_bytes = count * size_of::<InputEventEntry>();
    if rest.len() < entries_bytes {
        return Err(ProtoError::BufferTooSmall {
            expected: entries_bytes,
            actual: rest.len(),
        });
    }
    let (entries_slice, tail) = rest.split_at(entries_bytes);
    Ok((
        hdr,
        InputEntryIter {
            buf: entries_slice,
            remaining: count,
        },
        tail,
    ))
}

/// Writes an [`InputPacketHeader`] followed by `entries` into `dst`, returning total bytes written.
pub fn write_input_packet(
    hdr: &InputPacketHeader,
    entries: &[InputEventEntry],
    dst: &mut [u8],
) -> Result<usize, ProtoError> {
    if entries.len() != hdr.event_count as usize {
        return Err(ProtoError::PayloadTooLarge {
            len: entries.len(),
            max: hdr.event_count as usize,
        });
    }
    let total = size_of::<InputPacketHeader>() + core::mem::size_of_val(entries);
    if dst.len() < total {
        return Err(ProtoError::BufferTooSmall {
            expected: total,
            actual: dst.len(),
        });
    }

    let mut pos = write_header(hdr, dst)?;
    for entry in entries {
        pos += write_header(entry, &mut dst[pos..])?;
    }
    Ok(pos)
}

#[inline]
pub fn parse_cursor_update(buf: &[u8]) -> Result<(CursorUpdateHeader, &[u8]), ProtoError> {
    read_header::<CursorUpdateHeader>(buf)
}

#[inline]
pub fn ref_cursor_update(buf: &[u8]) -> Result<(&CursorUpdateHeader, &[u8]), ProtoError> {
    ref_header::<CursorUpdateHeader>(buf)
}

#[inline]
pub fn write_cursor_update(hdr: &CursorUpdateHeader, dst: &mut [u8]) -> Result<usize, ProtoError> {
    write_header(hdr, dst)
}

#[inline]
pub fn parse_cursor_shape_meta(buf: &[u8]) -> Result<(CursorShapeMeta, &[u8]), ProtoError> {
    read_header::<CursorShapeMeta>(buf)
}

#[inline]
pub fn ref_cursor_shape_meta(buf: &[u8]) -> Result<(&CursorShapeMeta, &[u8]), ProtoError> {
    ref_header::<CursorShapeMeta>(buf)
}

#[inline]
pub fn write_cursor_shape_meta(meta: &CursorShapeMeta, dst: &mut [u8]) -> Result<usize, ProtoError> {
    write_header(meta, dst)
}

#[inline]
pub fn parse_control_header(buf: &[u8]) -> Result<(ControlStreamHeader, &[u8]), ProtoError> {
    read_header::<ControlStreamHeader>(buf)
}

#[inline]
pub fn ref_control_header(buf: &[u8]) -> Result<(&ControlStreamHeader, &[u8]), ProtoError> {
    ref_header::<ControlStreamHeader>(buf)
}

#[inline]
pub fn write_control_header(
    hdr: &ControlStreamHeader,
    dst: &mut [u8],
) -> Result<usize, ProtoError> {
    write_header(hdr, dst)
}

/// Parses a [`ControlStreamHeader`] and slices out `payload_len` bytes (`(hdr, payload, tail)`).
pub fn parse_control_packet(
    buf: &[u8],
) -> Result<(ControlStreamHeader, &[u8], &[u8]), ProtoError> {
    let (hdr, rest) = parse_control_header(buf)?;
    let plen = hdr.payload_len as usize;
    if rest.len() < plen {
        return Err(ProtoError::BufferTooSmall {
            expected: plen,
            actual: rest.len(),
        });
    }
    let (payload, tail) = rest.split_at(plen);
    Ok((hdr, payload, tail))
}

#[inline]
pub fn parse_telemetry_packet(buf: &[u8]) -> Result<(TelemetrySyncPacket, &[u8]), ProtoError> {
    read_header::<TelemetrySyncPacket>(buf)
}

#[inline]
pub fn ref_telemetry_packet(buf: &[u8]) -> Result<(&TelemetrySyncPacket, &[u8]), ProtoError> {
    ref_header::<TelemetrySyncPacket>(buf)
}

#[inline]
pub fn write_telemetry_packet(
    pkt: &TelemetrySyncPacket,
    dst: &mut [u8],
) -> Result<usize, ProtoError> {
    write_header(pkt, dst)
}

/// Parses a 32-byte [`PunchProbePacket`], verifying `channel_type == ChannelId::PunchProbe (0xF1)`.
#[inline]
pub fn parse_punch_probe(buf: &[u8]) -> Result<(PunchProbePacket, &[u8]), ProtoError> {
    let (pkt, rest) = read_header::<PunchProbePacket>(buf)?;
    if pkt.channel_type != ChannelId::PunchProbe as u8 {
        return Err(ProtoError::UnknownChannel(pkt.channel_type));
    }
    Ok((pkt, rest))
}

/// Zero-copy borrows a 32-byte [`PunchProbePacket`] from an aligned buffer.
#[inline]
pub fn ref_punch_probe(buf: &[u8]) -> Result<(&PunchProbePacket, &[u8]), ProtoError> {
    let (pkt, rest) = ref_header::<PunchProbePacket>(buf)?;
    if pkt.channel_type != ChannelId::PunchProbe as u8 {
        return Err(ProtoError::UnknownChannel(pkt.channel_type));
    }
    Ok((pkt, rest))
}

#[inline]
pub fn write_punch_probe(pkt: &PunchProbePacket, dst: &mut [u8]) -> Result<usize, ProtoError> {
    if pkt.channel_type != ChannelId::PunchProbe as u8 {
        return Err(ProtoError::UnknownChannel(pkt.channel_type));
    }
    write_header(pkt, dst)
}

/// Parses and validates a 16-byte [`ZbIpcHeader`].
#[inline]
pub fn parse_ipc_header(buf: &[u8]) -> Result<(ZbIpcHeader, &[u8]), ProtoError> {
    let (hdr, rest) = read_header::<ZbIpcHeader>(buf)?;
    hdr.validate()?;
    Ok((hdr, rest))
}

/// Parses a complete IPC frame `(header, payload, trailing_bytes)` and validates magic/version/limits.
pub fn parse_ipc_frame(buf: &[u8]) -> Result<(ZbIpcHeader, &[u8], &[u8]), ProtoError> {
    let (hdr, rest) = parse_ipc_header(buf)?;
    let plen = hdr.payload_len as usize;
    if rest.len() < plen {
        return Err(ProtoError::BufferTooSmall {
            expected: plen,
            actual: rest.len(),
        });
    }
    let (payload, tail) = rest.split_at(plen);
    Ok((hdr, payload, tail))
}

/// Writes a validated [`ZbIpcHeader`] and `payload` into `dst`, returning total bytes written.
pub fn write_ipc_frame(
    hdr: &ZbIpcHeader,
    payload: &[u8],
    dst: &mut [u8],
) -> Result<usize, ProtoError> {
    hdr.validate()?;
    if payload.len() != hdr.payload_len as usize {
        return Err(ProtoError::PayloadTooLarge {
            len: payload.len(),
            max: hdr.payload_len as usize,
        });
    }
    let total = size_of::<ZbIpcHeader>() + payload.len();
    if dst.len() < total {
        return Err(ProtoError::BufferTooSmall {
            expected: total,
            actual: dst.len(),
        });
    }
    let pos = write_header(hdr, dst)?;
    dst[pos..pos + payload.len()].copy_from_slice(payload);
    Ok(total)
}

// ============================================================================
// 4. Zero-Allocation SliceReader / SliceWriter & PacketSlot Helpers
// ============================================================================

/// Zero-allocation cursor reader over an immutable byte slice.
pub struct SliceReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SliceReader<'a> {
    #[inline]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    pub const fn position(&self) -> usize {
        self.pos
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    pub fn remaining_slice(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    #[inline]
    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], ProtoError> {
        if self.remaining() < len {
            return Err(ProtoError::BufferTooSmall {
                expected: len,
                actual: self.remaining(),
            });
        }
        let out = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(out)
    }

    #[inline]
    pub fn read_u8(&mut self) -> Result<u8, ProtoError> {
        Ok(self.read_bytes(1)?[0])
    }

    #[inline]
    pub fn read_u16_le(&mut self) -> Result<u16, ProtoError> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    #[inline]
    pub fn read_u32_le(&mut self) -> Result<u32, ProtoError> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    #[inline]
    pub fn read_u64_le(&mut self) -> Result<u64, ProtoError> {
        let bytes = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    #[inline]
    pub fn read_varint(&mut self) -> Result<u64, ProtoError> {
        let (val, consumed) = decode_varint(&self.buf[self.pos..])?;
        self.pos += consumed;
        Ok(val)
    }

    #[inline]
    pub fn read_struct<T: FromBytes + KnownLayout + Immutable>(&mut self) -> Result<T, ProtoError> {
        let (val, rest) = read_header::<T>(&self.buf[self.pos..])?;
        self.pos = self.buf.len() - rest.len();
        Ok(val)
    }

    #[inline]
    pub fn read_ref<T: FromBytes + KnownLayout + Immutable>(
        &mut self,
    ) -> Result<&'a T, ProtoError> {
        let (val, rest) = ref_header::<T>(&self.buf[self.pos..])?;
        self.pos = self.buf.len() - rest.len();
        Ok(val)
    }
}

/// Zero-allocation cursor writer over a mutable byte slice.
pub struct SliceWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> SliceWriter<'a> {
    #[inline]
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    pub const fn written_len(&self) -> usize {
        self.pos
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    pub fn as_written(&self) -> &[u8] {
        &self.buf[..self.pos]
    }

    #[inline]
    pub fn write_bytes(&mut self, data: &[u8]) -> Result<(), ProtoError> {
        if self.remaining() < data.len() {
            return Err(ProtoError::BufferTooSmall {
                expected: data.len(),
                actual: self.remaining(),
            });
        }
        self.buf[self.pos..self.pos + data.len()].copy_from_slice(data);
        self.pos += data.len();
        Ok(())
    }

    #[inline]
    pub fn write_u8(&mut self, v: u8) -> Result<(), ProtoError> {
        self.write_bytes(&[v])
    }

    #[inline]
    pub fn write_u16_le(&mut self, v: u16) -> Result<(), ProtoError> {
        self.write_bytes(&v.to_le_bytes())
    }

    #[inline]
    pub fn write_u32_le(&mut self, v: u32) -> Result<(), ProtoError> {
        self.write_bytes(&v.to_le_bytes())
    }

    #[inline]
    pub fn write_u64_le(&mut self, v: u64) -> Result<(), ProtoError> {
        self.write_bytes(&v.to_le_bytes())
    }

    #[inline]
    pub fn write_varint(&mut self, v: u64) -> Result<usize, ProtoError> {
        let written = encode_varint(v, &mut self.buf[self.pos..])?;
        self.pos += written;
        Ok(written)
    }

    #[inline]
    pub fn write_struct<T: IntoBytes + Immutable>(&mut self, val: &T) -> Result<usize, ProtoError> {
        let written = write_header(val, &mut self.buf[self.pos..])?;
        self.pos += written;
        Ok(written)
    }
}

/// Returns a zero-allocation [`SliceWriter`] targeting the 1408-byte payload region
/// `slot.buf[64..1472)`.
#[inline]
pub fn slot_payload_writer(slot: &mut PacketSlot) -> SliceWriter<'_> {
    slot.payload_offset = PACKET_HEADROOM_BYTES as u16;
    slot.payload_len = 0;
    slot.total_wire_len = 0;
    SliceWriter::new(&mut slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + PACKET_MAX_PAYLOAD_BYTES])
}

/// Commits `payload_len` bytes written into `slot.buf[64..64+payload_len)` and updates metadata.
#[inline]
pub fn slot_commit_payload(slot: &mut PacketSlot, payload_len: usize) -> Result<(), ProtoError> {
    if payload_len > PACKET_MAX_PAYLOAD_BYTES {
        return Err(ProtoError::PayloadTooLarge {
            len: payload_len,
            max: PACKET_MAX_PAYLOAD_BYTES,
        });
    }
    slot.payload_offset = PACKET_HEADROOM_BYTES as u16;
    slot.payload_len = payload_len as u16;
    slot.total_wire_len = payload_len as u32;
    Ok(())
}

/// Writes the 12-byte [`OuterHeader`] into the headroom immediately preceding `payload_offset`
/// (`[52..64)` by default) and sets `total_wire_len = 12 + payload_len` (preserving an already
/// appended 16-byte AEAD tag if `slot_append_aead_tag` was called beforehand).
///
/// Canonical framing order: `slot_payload_writer` -> `slot_commit_payload` ->
/// `slot_write_outer_header` -> `slot_append_aead_tag`.
pub fn slot_write_outer_header(
    slot: &mut PacketSlot,
    outer: &OuterHeader,
) -> Result<(), ProtoError> {
    let payload_off = slot.payload_offset as usize;
    let payload_len = slot.payload_len as usize;
    if payload_off < size_of::<OuterHeader>()
        || payload_off + payload_len > PACKET_HEADROOM_BYTES + PACKET_MAX_PAYLOAD_BYTES
    {
        return Err(ProtoError::InvalidSlot(slot.slab_idx));
    }
    let hdr_start = payload_off - size_of::<OuterHeader>();
    write_outer_header(outer, &mut slot.buf[hdr_start..payload_off])?;
    let base_wire_len = size_of::<OuterHeader>() + payload_len;
    let has_tag = slot.total_wire_len as usize == payload_len + AEAD_TAG_BYTES
        || slot.total_wire_len as usize == base_wire_len + AEAD_TAG_BYTES;
    slot.total_wire_len = (base_wire_len + if has_tag { AEAD_TAG_BYTES } else { 0 }) as u32;
    Ok(())
}

/// Appends the 16-byte AEAD authentication tag right after the payload and updates `total_wire_len`.
pub fn slot_append_aead_tag(
    slot: &mut PacketSlot,
    tag: &[u8; AEAD_TAG_BYTES],
) -> Result<(), ProtoError> {
    let payload_off = slot.payload_offset as usize;
    let payload_len = slot.payload_len as usize;
    let tag_start = payload_off + payload_len;
    let tag_end = tag_start + AEAD_TAG_BYTES;
    if payload_off < size_of::<OuterHeader>() || tag_end > slot.buf.len() {
        return Err(ProtoError::InvalidSlot(slot.slab_idx));
    }
    slot.buf[tag_start..tag_end].copy_from_slice(tag);
    slot.total_wire_len = (size_of::<OuterHeader>() + payload_len + AEAD_TAG_BYTES) as u32;
    Ok(())
}

/// Returns the immutable payload slice `&slot.buf[payload_offset..payload_offset+payload_len]`.
#[inline]
pub fn slot_payload_slice(slot: &PacketSlot) -> Result<&[u8], ProtoError> {
    let start = slot.payload_offset as usize;
    let end = start.saturating_add(slot.payload_len as usize);
    if end > slot.buf.len() {
        return Err(ProtoError::InvalidSlot(slot.slab_idx));
    }
    Ok(&slot.buf[start..end])
}

/// Returns the mutable payload slice `&mut slot.buf[payload_offset..payload_offset+payload_len]`.
#[inline]
pub fn slot_payload_slice_mut(slot: &mut PacketSlot) -> Result<&mut [u8], ProtoError> {
    let start = slot.payload_offset as usize;
    let end = start.saturating_add(slot.payload_len as usize);
    if end > slot.buf.len() {
        return Err(ProtoError::InvalidSlot(slot.slab_idx));
    }
    Ok(&mut slot.buf[start..end])
}

/// Returns a [`SliceReader`] over the active payload slice of `slot`.
#[inline]
pub fn slot_payload_reader(slot: &PacketSlot) -> Result<SliceReader<'_>, ProtoError> {
    Ok(SliceReader::new(slot_payload_slice(slot)?))
}

/// Returns the full contiguous wire slice `[payload_offset - 12 .. payload_offset - 12 + total_wire_len]`.
#[inline]
pub fn slot_wire_slice(slot: &PacketSlot) -> Result<&[u8], ProtoError> {
    let start = (slot.payload_offset as usize)
        .checked_sub(size_of::<OuterHeader>())
        .ok_or(ProtoError::InvalidSlot(slot.slab_idx))?;
    let end = start.saturating_add(slot.total_wire_len as usize);
    if end > slot.buf.len() || (slot.total_wire_len as usize) < size_of::<OuterHeader>() {
        return Err(ProtoError::InvalidSlot(slot.slab_idx));
    }
    Ok(&slot.buf[start..end])
}

/// Returns the mutable full contiguous wire slice `[payload_offset - 12 .. payload_offset - 12 + total_wire_len]`.
#[inline]
pub fn slot_wire_slice_mut(slot: &mut PacketSlot) -> Result<&mut [u8], ProtoError> {
    let start = (slot.payload_offset as usize)
        .checked_sub(size_of::<OuterHeader>())
        .ok_or(ProtoError::InvalidSlot(slot.slab_idx))?;
    let end = start.saturating_add(slot.total_wire_len as usize);
    if end > slot.buf.len() || (slot.total_wire_len as usize) < size_of::<OuterHeader>() {
        return Err(ProtoError::InvalidSlot(slot.slab_idx));
    }
    Ok(&mut slot.buf[start..end])
}

/// Parses the [`OuterHeader`] from the headroom preceding `slot.payload_offset`.
#[inline]
pub fn slot_parse_outer_header(slot: &PacketSlot) -> Result<OuterHeader, ProtoError> {
    let wire = slot_wire_slice(slot)?;
    let (outer, _) = parse_outer_header(wire)?;
    Ok(outer)
}

/// Indexes an inbound wire datagram of `wire_len` bytes placed at `slot.buf[SLOT_OUTER_HEADER_OFFSET..]`
/// and parses its [`OuterHeader`].
pub fn slot_index_inbound_wire(
    slot: &mut PacketSlot,
    wire_len: usize,
    has_aead_tag: bool,
) -> Result<OuterHeader, ProtoError> {
    let min_len = size_of::<OuterHeader>() + if has_aead_tag { AEAD_TAG_BYTES } else { 0 };
    if wire_len < min_len {
        return Err(ProtoError::BufferTooSmall {
            expected: min_len,
            actual: wire_len,
        });
    }
    let max_wire = slot.buf.len() - SLOT_OUTER_HEADER_OFFSET;
    if wire_len > max_wire {
        return Err(ProtoError::PayloadTooLarge {
            len: wire_len,
            max: max_wire,
        });
    }
    let payload_len = wire_len - min_len;
    if payload_len > PACKET_MAX_PAYLOAD_BYTES {
        return Err(ProtoError::PayloadTooLarge {
            len: payload_len,
            max: PACKET_MAX_PAYLOAD_BYTES,
        });
    }

    let (outer, _) = parse_outer_header(&slot.buf[SLOT_OUTER_HEADER_OFFSET..SLOT_OUTER_HEADER_OFFSET + wire_len])?;
    slot.payload_offset = PACKET_HEADROOM_BYTES as u16;
    slot.payload_len = payload_len as u16;
    slot.total_wire_len = wire_len as u32;
    Ok(outer)
}
