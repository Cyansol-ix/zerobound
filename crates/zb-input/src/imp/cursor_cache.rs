//! 0 ms Hardware Cursor Shape Hash Cache (`BLAKE3` 128-bit), LZ4 Wire Codec,
//! `<= 1 KB` Chunking / Reliable Framing, and Software Cursor Fallback Policy.
//!
//! Aligns with technical specification `03` §2.1 and locked `zb-input` / `zb-proto` contracts.

use crate::contract::{
    CursorPixelFormat, CursorShapeDef, CursorStatePacket, CURSOR_CACHE_CAPACITY,
};
use bitflags::bitflags;
use bytes::{BufMut, Bytes, BytesMut};
use thiserror::Error;
use tracing::{debug, warn};
use zb_proto::CursorShapeMeta;

/// Maximum cursor width or height in pixels (`256x256`, per doc `03` §2.1).
pub const CURSOR_MAX_DIMENSION: u16 = 256;

/// Upper bound on uncompressed cursor pixel buffer bytes (`256 * 256 * 4 = 262_144`).
pub const CURSOR_MAX_UNCOMPRESSED_BYTES: usize =
    (CURSOR_MAX_DIMENSION as usize) * (CURSOR_MAX_DIMENSION as usize) * 4;

/// Packed byte length of `CursorStatePacket` (`16 + 4 + 4 + 2 + 2 + 1 + 1 = 30` bytes).
pub const CURSOR_STATE_PACKET_WIRE_BYTES: usize = core::mem::size_of::<CursorStatePacket>();

/// Compact wire frame length carrying `cursor_seq: u32` + `CursorStatePacket` (`34` bytes).
pub const CURSOR_STATE_FRAME_WIRE_BYTES: usize = 4 + CURSOR_STATE_PACKET_WIRE_BYTES;

/// Threshold (bytes) below which a compressed cursor shape may be sent directly on `0x03`.
pub const CURSOR_INLINE_WIRE_MAX_BYTES: usize = 1024;

/// Maximum compressed payload bytes per `0x03` `CursorBitmapChunk` so full frame stays `<= 1024 B`.
pub const CURSOR_CHUNK_MAX_PAYLOAD_BYTES: usize = 960;

/// Fixed wire header size for reliable `0x04` `CursorShapeDef` framing (`30` bytes).
pub const CURSOR_SHAPE_DEF_HEADER_BYTES: usize = 30;

/// Fixed wire header size for a `0x03` `CursorShapeChunk` (`34` bytes).
pub const CURSOR_CHUNK_HEADER_BYTES: usize = 34;

/// Consecutive `GetFramePointerShape` error count on Secure Desktop before falling back to video cursor.
pub const SECURE_DESKTOP_FALLBACK_ERROR_THRESHOLD: u32 = 2;

bitflags! {
    /// Bitflags carried in `CursorStatePacket::flags` (doc `03` §2.1).
    #[repr(transparent)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CursorStateFlags: u8 {
        /// Bit 0: Remote cursor is visible.
        const VISIBLE           = 0x01;
        /// Bit 1: Remote host is in FPS/3D Relative Mouse mode.
        const RELATIVE_MODE     = 0x02;
        /// Bit 2: `shape_id` is present in the 64-slot LRU shape cache (no bitmap attached).
        const SHAPE_CACHED      = 0x04;
        /// Bit 3: Software cursor fallback active (host renders cursor into video, client hides local).
        const SOFTWARE_FALLBACK = 0x08;
    }
}

/// Errors produced by cursor shape hashing, LZ4 compression/decompression, or wire framing.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CursorCacheError {
    #[error("invalid cursor dimensions {width}x{height} (allowed 1..={CURSOR_MAX_DIMENSION})")]
    InvalidDimensions { width: u16, height: u16 },
    #[error("invalid cursor hotspot ({hotspot_x}, {hotspot_y}) for {width}x{height}")]
    InvalidHotspot {
        hotspot_x: u16,
        hotspot_y: u16,
        width: u16,
        height: u16,
    },
    #[error("raw pixel length mismatch: expected {expected} bytes, got {actual}")]
    PixelLengthMismatch { expected: usize, actual: usize },
    #[error("invalid cursor pixel format discriminant: {0:#04x}")]
    InvalidPixelFormat(u8),
    #[error("buffer too small: need at least {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },
    #[error("corrupt or truncated compressed cursor payload")]
    CorruptCompressedData,
    #[error("rejected decompression bomb: declared {declared} bytes, allowed {max_allowed}")]
    DecompressionBomb { declared: usize, max_allowed: usize },
    #[error("compressed payload size {actual} exceeds bounded maximum {max_allowed}")]
    CompressedPayloadTooLarge { actual: usize, max_allowed: usize },
    #[error("LZ4 decompression failed: {0}")]
    Lz4DecompressFailed(String),
    #[error("cursor shape_id BLAKE3 verification mismatch")]
    ShapeIdMismatch,
    #[error("invalid cursor chunk metadata: idx={chunk_idx}, total={chunk_total}")]
    InvalidChunkMeta { chunk_idx: u8, chunk_total: u8 },
    #[error("cursor shape requires {chunks} chunks which exceeds u8::MAX (255)")]
    TooManyChunks { chunks: usize },
}

/// Converts a raw discriminant byte into `CursorPixelFormat`.
#[inline]
pub const fn cursor_pixel_format_from_u8(v: u8) -> Result<CursorPixelFormat, CursorCacheError> {
    match v {
        0x01 => Ok(CursorPixelFormat::Rgba8888Premul),
        0x02 => Ok(CursorPixelFormat::Monochrome1bpp),
        0x03 => Ok(CursorPixelFormat::MaskedColor32),
        other => Err(CursorCacheError::InvalidPixelFormat(other)),
    }
}

/// Validates cursor dimensions and hotspot, returning the exact expected uncompressed byte length.
pub fn expected_raw_pixel_bytes(
    format: CursorPixelFormat,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
) -> Result<usize, CursorCacheError> {
    if width == 0 || height == 0 || width > CURSOR_MAX_DIMENSION || height > CURSOR_MAX_DIMENSION {
        return Err(CursorCacheError::InvalidDimensions { width, height });
    }
    if hotspot_x >= width || hotspot_y >= height {
        return Err(CursorCacheError::InvalidHotspot {
            hotspot_x,
            hotspot_y,
            width,
            height,
        });
    }
    let w = width as usize;
    let h = height as usize;
    let expected = match format {
        CursorPixelFormat::Rgba8888Premul | CursorPixelFormat::MaskedColor32 => w * h * 4,
        // Monochrome 1bpp carries upper AND mask + lower XOR mask (2 bitplanes).
        CursorPixelFormat::Monochrome1bpp => w.div_ceil(8) * h * 2,
    };
    debug_assert!(expected <= CURSOR_MAX_UNCOMPRESSED_BYTES);
    Ok(expected)
}

/// Computes the 128-bit `shape_id = BLAKE3(format || width || height || hotspot_x || hotspot_y || pixel_bytes)[0..16]`.
pub fn compute_cursor_shape_id(
    format: CursorPixelFormat,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    raw_pixels: &[u8],
) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&[format as u8]);
    hasher.update(&width.to_le_bytes());
    hasher.update(&height.to_le_bytes());
    hasher.update(&hotspot_x.to_le_bytes());
    hasher.update(&hotspot_y.to_le_bytes());
    hasher.update(raw_pixels);
    let digest = hasher.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest.as_bytes()[..16]);
    id
}

/// Derives the 16-bit short cursor hash used in `CursorUpdateHeader::cursor_hash`
/// and `InputPacketHeader::ack_cursor_hash`.
#[inline]
pub const fn cursor_shape_hash16(shape_id: &[u8; 16]) -> u16 {
    u16::from_le_bytes([shape_id[0], shape_id[1]])
}

/// Validates and LZ4-compresses raw cursor pixels into a `CursorShapeDef`.
pub fn compress_cursor_shape(
    format: CursorPixelFormat,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    raw_pixels: &[u8],
) -> Result<CursorShapeDef, CursorCacheError> {
    let expected = expected_raw_pixel_bytes(format, width, height, hotspot_x, hotspot_y)?;
    if raw_pixels.len() != expected {
        return Err(CursorCacheError::PixelLengthMismatch {
            expected,
            actual: raw_pixels.len(),
        });
    }
    let shape_id = compute_cursor_shape_id(format, width, height, hotspot_x, hotspot_y, raw_pixels);
    let pixel_data = lz4_flex::compress_prepend_size(raw_pixels);
    Ok(CursorShapeDef {
        shape_id,
        format,
        width,
        height,
        hotspot_x,
        hotspot_y,
        pixel_data,
    })
}

/// Safely decompresses a `CursorShapeDef` with strict dimension, decompression-bomb,
/// and 128-bit `BLAKE3` integrity validation.
pub fn decompress_cursor_shape(def: &CursorShapeDef) -> Result<Vec<u8>, CursorCacheError> {
    let expected = expected_raw_pixel_bytes(
        def.format,
        def.width,
        def.height,
        def.hotspot_x,
        def.hotspot_y,
    )?;

    if def.pixel_data.len() < 4 {
        return Err(CursorCacheError::CorruptCompressedData);
    }

    // Worst-case LZ4 block expansion for incompressible input is `n + n/255 + 16`, plus 4B size prefix.
    let max_compressed = expected + (expected / 255) + 64;
    if def.pixel_data.len() > max_compressed {
        warn!(
            actual = def.pixel_data.len(),
            max_allowed = max_compressed,
            "rejected oversized compressed cursor payload"
        );
        return Err(CursorCacheError::CompressedPayloadTooLarge {
            actual: def.pixel_data.len(),
            max_allowed: max_compressed,
        });
    }

    // Inspect prepended 4-byte LE uncompressed size BEFORE allocating or invoking LZ4.
    let declared = u32::from_le_bytes([
        def.pixel_data[0],
        def.pixel_data[1],
        def.pixel_data[2],
        def.pixel_data[3],
    ]) as usize;

    if declared > CURSOR_MAX_UNCOMPRESSED_BYTES || declared != expected {
        warn!(
            declared,
            expected, "rejected cursor decompression bomb or mismatched uncompressed size"
        );
        return Err(CursorCacheError::DecompressionBomb {
            declared,
            max_allowed: expected,
        });
    }

    // Decompress with the strictly validated `expected` output cap so a forged stream cannot OOM.
    let raw = lz4_flex::block::decompress(&def.pixel_data[4..], expected)
        .map_err(|e| CursorCacheError::Lz4DecompressFailed(e.to_string()))?;

    if raw.len() != expected {
        return Err(CursorCacheError::PixelLengthMismatch {
            expected,
            actual: raw.len(),
        });
    }

    let computed_id = compute_cursor_shape_id(
        def.format,
        def.width,
        def.height,
        def.hotspot_x,
        def.hotspot_y,
        &raw,
    );
    if computed_id != def.shape_id {
        return Err(CursorCacheError::ShapeIdMismatch);
    }

    Ok(raw)
}

/// Safe little-endian encoder for `CursorStatePacket` (30 bytes, zero unaligned references).
#[inline]
pub fn encode_cursor_state_packet(
    pkt: &CursorStatePacket,
    out: &mut [u8],
) -> Result<usize, CursorCacheError> {
    if out.len() < CURSOR_STATE_PACKET_WIRE_BYTES {
        return Err(CursorCacheError::BufferTooSmall {
            expected: CURSOR_STATE_PACKET_WIRE_BYTES,
            actual: out.len(),
        });
    }
    let shape_id = pkt.shape_id;
    let norm_x = pkt.norm_x;
    let norm_y = pkt.norm_y;
    let hotspot_x = pkt.hotspot_x;
    let hotspot_y = pkt.hotspot_y;
    let display_index = pkt.display_index;
    let flags = pkt.flags;

    out[0..16].copy_from_slice(&shape_id);
    out[16..20].copy_from_slice(&norm_x.to_le_bytes());
    out[20..24].copy_from_slice(&norm_y.to_le_bytes());
    out[24..26].copy_from_slice(&hotspot_x.to_le_bytes());
    out[26..28].copy_from_slice(&hotspot_y.to_le_bytes());
    out[28] = display_index;
    out[29] = flags;
    Ok(CURSOR_STATE_PACKET_WIRE_BYTES)
}

/// Safe little-endian decoder for `CursorStatePacket` (30 bytes).
#[inline]
pub fn decode_cursor_state_packet(buf: &[u8]) -> Result<CursorStatePacket, CursorCacheError> {
    if buf.len() < CURSOR_STATE_PACKET_WIRE_BYTES {
        return Err(CursorCacheError::BufferTooSmall {
            expected: CURSOR_STATE_PACKET_WIRE_BYTES,
            actual: buf.len(),
        });
    }
    let mut shape_id = [0u8; 16];
    shape_id.copy_from_slice(&buf[0..16]);
    Ok(CursorStatePacket {
        shape_id,
        norm_x: u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]),
        norm_y: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
        hotspot_x: u16::from_le_bytes([buf[24], buf[25]]),
        hotspot_y: u16::from_le_bytes([buf[26], buf[27]]),
        display_index: buf[28],
        flags: buf[29],
    })
}

/// Sequenced 34-byte compact cursor state wire frame (`cursor_seq: u32` + `CursorStatePacket`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorStateWireFrame {
    pub cursor_seq: u32,
    pub state: CursorStatePacket,
}

impl CursorStateWireFrame {
    /// Encodes into exactly 34 bytes (`CURSOR_STATE_FRAME_WIRE_BYTES`).
    #[inline]
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, CursorCacheError> {
        if out.len() < CURSOR_STATE_FRAME_WIRE_BYTES {
            return Err(CursorCacheError::BufferTooSmall {
                expected: CURSOR_STATE_FRAME_WIRE_BYTES,
                actual: out.len(),
            });
        }
        out[0..4].copy_from_slice(&self.cursor_seq.to_le_bytes());
        encode_cursor_state_packet(&self.state, &mut out[4..])?;
        Ok(CURSOR_STATE_FRAME_WIRE_BYTES)
    }

    /// Decodes a 34-byte compact cursor state frame.
    #[inline]
    pub fn decode(buf: &[u8]) -> Result<Self, CursorCacheError> {
        if buf.len() < CURSOR_STATE_FRAME_WIRE_BYTES {
            return Err(CursorCacheError::BufferTooSmall {
                expected: CURSOR_STATE_FRAME_WIRE_BYTES,
                actual: buf.len(),
            });
        }
        let cursor_seq = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let state = decode_cursor_state_packet(&buf[4..])?;
        Ok(Self { cursor_seq, state })
    }
}

/// Cached entry stored inside the 64-slot `CursorShapeCache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedCursorShape {
    pub shape_id: [u8; 16],
    pub format: CursorPixelFormat,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    /// Uncompressed raw pixels (empty on Host-only tracking caches if `raw_pixels` not retained).
    pub raw_pixels: Vec<u8>,
}

#[derive(Debug, Clone)]
struct LruSlot {
    entry: CachedCursorShape,
    last_used_tick: u64,
}

/// Fixed 64-slot (`CURSOR_CACHE_CAPACITY = 64`) LRU cursor shape cache for Host and Client.
#[derive(Debug, Clone)]
pub struct CursorShapeCache {
    slots: Vec<LruSlot>,
    tick: u64,
}

impl Default for CursorShapeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorShapeCache {
    /// Creates an empty cache with fixed upper capacity `CURSOR_CACHE_CAPACITY` (64).
    pub fn new() -> Self {
        Self {
            slots: Vec::with_capacity(CURSOR_CACHE_CAPACITY),
            tick: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        CURSOR_CACHE_CAPACITY
    }

    #[inline]
    pub fn clear(&mut self) {
        self.slots.clear();
        self.tick = 0;
    }

    /// Non-mutating membership check.
    #[inline]
    pub fn contains(&self, shape_id: &[u8; 16]) -> bool {
        self.slots.iter().any(|s| &s.entry.shape_id == shape_id)
    }

    /// Non-mutating lookup (does not refresh LRU recency).
    #[inline]
    pub fn peek(&self, shape_id: &[u8; 16]) -> Option<&CachedCursorShape> {
        self.slots
            .iter()
            .find(|s| &s.entry.shape_id == shape_id)
            .map(|s| &s.entry)
    }

    /// LRU lookup; refreshes recency on hit.
    pub fn get(&mut self, shape_id: &[u8; 16]) -> Option<&CachedCursorShape> {
        let pos = self
            .slots
            .iter()
            .position(|s| &s.entry.shape_id == shape_id)?;
        self.tick = self.tick.wrapping_add(1);
        self.slots[pos].last_used_tick = self.tick;
        Some(&self.slots[pos].entry)
    }

    /// Inserts or refreshes a cursor shape. Returns the evicted `shape_id` if the 64-slot cache was full.
    pub fn insert(&mut self, entry: CachedCursorShape) -> Option<[u8; 16]> {
        self.tick = self.tick.wrapping_add(1);
        let now_tick = self.tick;

        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.entry.shape_id == entry.shape_id)
        {
            slot.entry = entry;
            slot.last_used_tick = now_tick;
            return None;
        }

        if self.slots.len() < CURSOR_CACHE_CAPACITY {
            self.slots.push(LruSlot {
                entry,
                last_used_tick: now_tick,
            });
            return None;
        }

        // Evict the least-recently-used slot (minimum `last_used_tick`).
        let mut lru_idx = 0usize;
        let mut lru_tick = self.slots[0].last_used_tick;
        for (i, slot) in self.slots.iter().enumerate().skip(1) {
            if slot.last_used_tick < lru_tick {
                lru_tick = slot.last_used_tick;
                lru_idx = i;
            }
        }
        let evicted = self.slots[lru_idx].entry.shape_id;
        self.slots[lru_idx] = LruSlot {
            entry,
            last_used_tick: now_tick,
        };
        Some(evicted)
    }

    /// Validates, decompresses, and caches a received `CursorShapeDef` on the Client side.
    pub fn insert_compressed(
        &mut self,
        def: &CursorShapeDef,
    ) -> Result<Option<[u8; 16]>, CursorCacheError> {
        let raw_pixels = decompress_cursor_shape(def)?;
        let evicted = self.insert(CachedCursorShape {
            shape_id: def.shape_id,
            format: def.format,
            width: def.width,
            height: def.height,
            hotspot_x: def.hotspot_x,
            hotspot_y: def.hotspot_y,
            raw_pixels,
        });
        Ok(evicted)
    }
}

/// Transport selection for delivering a `CursorShapeDef` on cache miss (doc `03` §2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorShapeTransport {
    /// Small shape (`<= 1 KB` wire size): sent directly via `0x03` `CursorBitmapChunk` packets.
    Channel0x03Chunks(Vec<CursorShapeChunk>),
    /// Larger shape (`> 1 KB` wire size): framed for `0x04` reliable control stream.
    Channel0x04Reliable(Bytes),
}

/// Single `<= 1 KB` cursor bitmap chunk carrying `zb_proto::CursorShapeMeta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShapeChunk {
    pub cursor_seq: u32,
    pub shape_id: [u8; 16],
    pub format: CursorPixelFormat,
    pub meta: CursorShapeMeta,
    pub payload: Bytes,
}

impl CursorShapeChunk {
    /// Encodes this chunk to wire bytes (`34 + payload.len()`, always `<= 1024 B`).
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(CURSOR_CHUNK_HEADER_BYTES + self.payload.len());
        buf.put_u32_le(self.cursor_seq);
        buf.put_slice(&self.shape_id);
        buf.put_u8(self.format as u8);
        buf.put_u8(0); // reserved
        buf.put_u16_le(self.meta.pos_x);
        buf.put_u16_le(self.meta.pos_y);
        buf.put_u16_le(self.meta.width);
        buf.put_u16_le(self.meta.height);
        buf.put_u8(self.meta.hotspot_x);
        buf.put_u8(self.meta.hotspot_y);
        buf.put_u8(self.meta.chunk_idx);
        buf.put_u8(self.meta.chunk_total);
        buf.put_slice(&self.payload);
        buf.freeze()
    }

    /// Decodes a wire-encoded `CursorShapeChunk`.
    pub fn decode(buf: &[u8]) -> Result<Self, CursorCacheError> {
        if buf.len() < CURSOR_CHUNK_HEADER_BYTES {
            return Err(CursorCacheError::BufferTooSmall {
                expected: CURSOR_CHUNK_HEADER_BYTES,
                actual: buf.len(),
            });
        }
        let cursor_seq = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let mut shape_id = [0u8; 16];
        shape_id.copy_from_slice(&buf[4..20]);
        let format = cursor_pixel_format_from_u8(buf[20])?;
        let pos_x = u16::from_le_bytes([buf[22], buf[23]]);
        let pos_y = u16::from_le_bytes([buf[24], buf[25]]);
        let width = u16::from_le_bytes([buf[26], buf[27]]);
        let height = u16::from_le_bytes([buf[28], buf[29]]);
        let hotspot_x = buf[30];
        let hotspot_y = buf[31];
        let chunk_idx = buf[32];
        let chunk_total = buf[33];

        if chunk_total == 0 || chunk_idx >= chunk_total {
            return Err(CursorCacheError::InvalidChunkMeta {
                chunk_idx,
                chunk_total,
            });
        }
        let payload_slice = &buf[CURSOR_CHUNK_HEADER_BYTES..];
        if payload_slice.len() > CURSOR_CHUNK_MAX_PAYLOAD_BYTES {
            return Err(CursorCacheError::CompressedPayloadTooLarge {
                actual: payload_slice.len(),
                max_allowed: CURSOR_CHUNK_MAX_PAYLOAD_BYTES,
            });
        }
        // Validate dimensions and hotspot bounds immediately.
        let _ = expected_raw_pixel_bytes(
            format,
            width,
            height,
            u16::from(hotspot_x),
            u16::from(hotspot_y),
        )?;

        Ok(Self {
            cursor_seq,
            shape_id,
            format,
            meta: CursorShapeMeta {
                pos_x,
                pos_y,
                width,
                height,
                hotspot_x,
                hotspot_y,
                chunk_idx,
                chunk_total,
            },
            payload: Bytes::copy_from_slice(payload_slice),
        })
    }
}

/// Splits a compressed `CursorShapeDef` into `<= 1 KB` chunks carrying `zb_proto::CursorShapeMeta`.
pub fn split_cursor_shape_chunks(
    def: &CursorShapeDef,
    pos_x: u16,
    pos_y: u16,
    cursor_seq: u32,
) -> Result<Vec<CursorShapeChunk>, CursorCacheError> {
    let _ = expected_raw_pixel_bytes(
        def.format,
        def.width,
        def.height,
        def.hotspot_x,
        def.hotspot_y,
    )?;
    if def.pixel_data.is_empty() {
        return Err(CursorCacheError::CorruptCompressedData);
    }

    let total_chunks = def.pixel_data.len().div_ceil(CURSOR_CHUNK_MAX_PAYLOAD_BYTES);
    if total_chunks > u8::MAX as usize {
        return Err(CursorCacheError::TooManyChunks {
            chunks: total_chunks,
        });
    }

    let hotspot_x = u8::try_from(def.hotspot_x).map_err(|_| CursorCacheError::InvalidHotspot {
        hotspot_x: def.hotspot_x,
        hotspot_y: def.hotspot_y,
        width: def.width,
        height: def.height,
    })?;
    let hotspot_y = u8::try_from(def.hotspot_y).map_err(|_| CursorCacheError::InvalidHotspot {
        hotspot_x: def.hotspot_x,
        hotspot_y: def.hotspot_y,
        width: def.width,
        height: def.height,
    })?;

    let mut chunks = Vec::with_capacity(total_chunks);
    for (idx, slice) in def
        .pixel_data
        .chunks(CURSOR_CHUNK_MAX_PAYLOAD_BYTES)
        .enumerate()
    {
        chunks.push(CursorShapeChunk {
            cursor_seq,
            shape_id: def.shape_id,
            format: def.format,
            meta: CursorShapeMeta {
                pos_x,
                pos_y,
                width: def.width,
                height: def.height,
                hotspot_x,
                hotspot_y,
                chunk_idx: idx as u8,
                chunk_total: total_chunks as u8,
            },
            payload: Bytes::copy_from_slice(slice),
        });
    }
    Ok(chunks)
}

/// Encodes a `CursorShapeDef` into a reliable `0x04` binary frame (`30 B` header + LZ4 bytes).
pub fn encode_cursor_shape_def_frame(def: &CursorShapeDef) -> Result<Bytes, CursorCacheError> {
    let expected = expected_raw_pixel_bytes(
        def.format,
        def.width,
        def.height,
        def.hotspot_x,
        def.hotspot_y,
    )?;
    let max_compressed = expected + (expected / 255) + 64;
    if def.pixel_data.len() > max_compressed {
        return Err(CursorCacheError::CompressedPayloadTooLarge {
            actual: def.pixel_data.len(),
            max_allowed: max_compressed,
        });
    }
    let mut buf = BytesMut::with_capacity(CURSOR_SHAPE_DEF_HEADER_BYTES + def.pixel_data.len());
    buf.put_slice(&def.shape_id);
    buf.put_u8(def.format as u8);
    buf.put_u8(0);
    buf.put_u16_le(def.width);
    buf.put_u16_le(def.height);
    buf.put_u16_le(def.hotspot_x);
    buf.put_u16_le(def.hotspot_y);
    buf.put_u32_le(def.pixel_data.len() as u32);
    buf.put_slice(&def.pixel_data);
    Ok(buf.freeze())
}

/// Decodes a reliable `0x04` binary frame into a `CursorShapeDef` (validating bounds before copying).
pub fn decode_cursor_shape_def_frame(buf: &[u8]) -> Result<CursorShapeDef, CursorCacheError> {
    if buf.len() < CURSOR_SHAPE_DEF_HEADER_BYTES {
        return Err(CursorCacheError::BufferTooSmall {
            expected: CURSOR_SHAPE_DEF_HEADER_BYTES,
            actual: buf.len(),
        });
    }
    let mut shape_id = [0u8; 16];
    shape_id.copy_from_slice(&buf[0..16]);
    let format = cursor_pixel_format_from_u8(buf[16])?;
    let width = u16::from_le_bytes([buf[18], buf[19]]);
    let height = u16::from_le_bytes([buf[20], buf[21]]);
    let hotspot_x = u16::from_le_bytes([buf[22], buf[23]]);
    let hotspot_y = u16::from_le_bytes([buf[24], buf[25]]);
    let payload_len = u32::from_le_bytes([buf[26], buf[27], buf[28], buf[29]]) as usize;

    let expected = expected_raw_pixel_bytes(format, width, height, hotspot_x, hotspot_y)?;
    let max_compressed = expected + (expected / 255) + 64;
    if payload_len > max_compressed {
        return Err(CursorCacheError::CompressedPayloadTooLarge {
            actual: payload_len,
            max_allowed: max_compressed,
        });
    }
    let total_needed = CURSOR_SHAPE_DEF_HEADER_BYTES + payload_len;
    if buf.len() < total_needed {
        return Err(CursorCacheError::BufferTooSmall {
            expected: total_needed,
            actual: buf.len(),
        });
    }
    Ok(CursorShapeDef {
        shape_id,
        format,
        width,
        height,
        hotspot_x,
        hotspot_y,
        pixel_data: buf[CURSOR_SHAPE_DEF_HEADER_BYTES..total_needed].to_vec(),
    })
}

/// Client-side reassembler for `<= 1 KB` `CursorShapeChunk` sequences.
#[derive(Debug, Default)]
pub struct CursorChunkReassembler {
    active_shape_id: Option<[u8; 16]>,
    active_seq: u32,
    format: Option<CursorPixelFormat>,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    chunk_total: u8,
    received_count: u8,
    chunks: Vec<Option<Bytes>>,
}

impl CursorChunkReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.active_shape_id = None;
        self.active_seq = 0;
        self.format = None;
        self.width = 0;
        self.height = 0;
        self.hotspot_x = 0;
        self.hotspot_y = 0;
        self.chunk_total = 0;
        self.received_count = 0;
        self.chunks.clear();
    }

    /// Feeds a chunk; when all chunks for the shape have arrived, decompresses, verifies `BLAKE3`,
    /// and returns `Ok(Some(CachedCursorShape))`.
    pub fn push_chunk(
        &mut self,
        chunk: CursorShapeChunk,
    ) -> Result<Option<CachedCursorShape>, CursorCacheError> {
        let total = chunk.meta.chunk_total;
        let idx = chunk.meta.chunk_idx;
        if total == 0 || idx >= total {
            return Err(CursorCacheError::InvalidChunkMeta {
                chunk_idx: idx,
                chunk_total: total,
            });
        }
        let _ = expected_raw_pixel_bytes(
            chunk.format,
            chunk.meta.width,
            chunk.meta.height,
            u16::from(chunk.meta.hotspot_x),
            u16::from(chunk.meta.hotspot_y),
        )?;

        let needs_reset = self.active_shape_id != Some(chunk.shape_id)
            || self.active_seq != chunk.cursor_seq
            || self.chunk_total != total;
        if needs_reset {
            self.active_shape_id = Some(chunk.shape_id);
            self.active_seq = chunk.cursor_seq;
            self.format = Some(chunk.format);
            self.width = chunk.meta.width;
            self.height = chunk.meta.height;
            self.hotspot_x = u16::from(chunk.meta.hotspot_x);
            self.hotspot_y = u16::from(chunk.meta.hotspot_y);
            self.chunk_total = total;
            self.received_count = 0;
            self.chunks.clear();
            self.chunks.resize(total as usize, None);
        }

        let slot = &mut self.chunks[idx as usize];
        if slot.is_none() {
            *slot = Some(chunk.payload);
            self.received_count += 1;
        }

        if self.received_count < self.chunk_total {
            return Ok(None);
        }

        let total_bytes: usize = self
            .chunks
            .iter()
            .filter_map(|c| c.as_ref().map(Bytes::len))
            .sum();
        let mut combined = Vec::with_capacity(total_bytes);
        for p in self.chunks.iter().flatten() {
            combined.extend_from_slice(p);
        }

        let def = CursorShapeDef {
            shape_id: self.active_shape_id.unwrap_or([0u8; 16]),
            format: self.format.unwrap_or(CursorPixelFormat::Rgba8888Premul),
            width: self.width,
            height: self.height,
            hotspot_x: self.hotspot_x,
            hotspot_y: self.hotspot_y,
            pixel_data: combined,
        };
        self.reset();

        let raw_pixels = decompress_cursor_shape(&def)?;
        Ok(Some(CachedCursorShape {
            shape_id: def.shape_id,
            format: def.format,
            width: def.width,
            height: def.height,
            hotspot_x: def.hotspot_x,
            hotspot_y: def.hotspot_y,
            raw_pixels,
        }))
    }
}

/// Reason why the Host switched to video-composited cursor rendering (doc `03` §2.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftwareCursorFallbackReason {
    /// Normal 0 ms hardware cursor separation active.
    None,
    /// Host entered Secure Desktop (`Winlogon`/UAC) and `GetFramePointerShape` failed `>= 2` frames.
    SecureDesktopErrorFallback,
    /// Fullscreen game hides OS cursor without entering FPS relative mode (draws custom in-game pointer).
    GameCustomCursor,
    /// User enabled cursor-inclusive diagnostic screen recording.
    DiagnosticRecording,
}

/// Output decision of `SoftwareCursorPolicy::evaluate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoftwareCursorDecision {
    /// Whether the Host encoder/capture layer must composite the OS cursor into the video frame.
    pub show_cursor_in_video: bool,
    /// Whether the Client must hide its local hardware cursor overlay to avoid duplicate cursors.
    pub hide_client_local_cursor: bool,
    pub reason: SoftwareCursorFallbackReason,
}

/// Inputs to `SoftwareCursorPolicy::evaluate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SoftwareCursorEvalInput {
    pub in_secure_desktop: bool,
    pub pointer_shape_query_failed: bool,
    pub fullscreen_exclusive_app: bool,
    pub os_cursor_visible: bool,
    pub relative_mouse_active: bool,
    pub diagnostic_recording: bool,
}

/// Evaluates the 3 exact Software Cursor Fallback boundary conditions from doc `03` §2.1.2.
#[derive(Debug, Clone, Copy, Default)]
pub struct SoftwareCursorPolicy {
    consecutive_secure_desktop_errors: u32,
}

impl SoftwareCursorPolicy {
    pub const fn new() -> Self {
        Self {
            consecutive_secure_desktop_errors: 0,
        }
    }

    #[inline]
    pub const fn consecutive_secure_desktop_errors(&self) -> u32 {
        self.consecutive_secure_desktop_errors
    }

    pub fn reset(&mut self) {
        self.consecutive_secure_desktop_errors = 0;
    }

    pub fn evaluate(&mut self, input: SoftwareCursorEvalInput) -> SoftwareCursorDecision {
        if input.in_secure_desktop && input.pointer_shape_query_failed {
            self.consecutive_secure_desktop_errors =
                self.consecutive_secure_desktop_errors.saturating_add(1);
        } else {
            self.consecutive_secure_desktop_errors = 0;
        }

        // Condition 3: Diagnostic cursor-inclusive recording takes highest explicit priority.
        if input.diagnostic_recording {
            return SoftwareCursorDecision {
                show_cursor_in_video: true,
                hide_client_local_cursor: true,
                reason: SoftwareCursorFallbackReason::DiagnosticRecording,
            };
        }

        // Condition 1: Secure Desktop transition with >= 2 consecutive GetFramePointerShape errors.
        if input.in_secure_desktop
            && self.consecutive_secure_desktop_errors >= SECURE_DESKTOP_FALLBACK_ERROR_THRESHOLD
        {
            debug!(
                errors = self.consecutive_secure_desktop_errors,
                "enabling software cursor fallback on Secure Desktop"
            );
            return SoftwareCursorDecision {
                show_cursor_in_video: true,
                hide_client_local_cursor: true,
                reason: SoftwareCursorFallbackReason::SecureDesktopErrorFallback,
            };
        }

        // Condition 2: Fullscreen game hides OS cursor while NOT in FPS relative mode (MOBA/strategy custom pointer).
        // The video stream already contains the game's own rendered pointer; keep client OS cursor hidden.
        if input.fullscreen_exclusive_app && !input.os_cursor_visible && !input.relative_mouse_active
        {
            return SoftwareCursorDecision {
                show_cursor_in_video: false,
                hide_client_local_cursor: true,
                reason: SoftwareCursorFallbackReason::GameCustomCursor,
            };
        }

        SoftwareCursorDecision {
            show_cursor_in_video: false,
            hide_client_local_cursor: false,
            reason: SoftwareCursorFallbackReason::None,
        }
    }
}

/// Host-side raw cursor capture sample fed into `HostCursorSync`.
#[derive(Debug, Clone, Copy)]
pub struct HostCursorSample<'a> {
    pub format: CursorPixelFormat,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub raw_pixels: &'a [u8],
    pub norm_x: u32,
    pub norm_y: u32,
    pub pos_x: u16,
    pub pos_y: u16,
    pub display_index: u8,
    pub visible: bool,
    pub relative_mode: bool,
    pub fallback_input: SoftwareCursorEvalInput,
}

/// Output emitted by `HostCursorSync::process_sample`.
#[derive(Debug, Clone)]
pub enum HostCursorEmit {
    /// Cache hit (or hidden/fallback): emit ONLY the compact 34-byte sequenced `CursorStateWireFrame`.
    StateOnly {
        frame: CursorStateWireFrame,
        fallback: SoftwareCursorDecision,
    },
    /// Cache miss: emit the shape definition (chunked `<= 1 KB` on `0x03` or framed for `0x04`)
    /// alongside the compact 34-byte state frame.
    ShapeAndState {
        frame: CursorStateWireFrame,
        shape_def: CursorShapeDef,
        transport: CursorShapeTransport,
        evicted_shape_id: Option<[u8; 16]>,
        fallback: SoftwareCursorDecision,
    },
}

/// Host-side hardware cursor synchronizer pairing the 64-slot `CursorShapeCache`
/// with `SoftwareCursorPolicy`.
#[derive(Debug, Default)]
pub struct HostCursorSync {
    cache: CursorShapeCache,
    fallback_policy: SoftwareCursorPolicy,
    cursor_seq: u32,
}

impl HostCursorSync {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn cache(&self) -> &CursorShapeCache {
        &self.cache
    }

    #[inline]
    pub fn fallback_policy(&self) -> &SoftwareCursorPolicy {
        &self.fallback_policy
    }

    /// Clears cached shape knowledge (e.g. on client reconnect or cache reset).
    pub fn reset(&mut self) {
        self.cache.clear();
        self.fallback_policy.reset();
        self.cursor_seq = 0;
    }

    /// Processes a captured Host cursor sample, emitting either a 34-byte state-only update
    /// on cache hit or an LZ4-compressed `CursorShapeDef` + transport payload on cache miss.
    pub fn process_sample(
        &mut self,
        sample: HostCursorSample<'_>,
    ) -> Result<HostCursorEmit, CursorCacheError> {
        let fallback = self.fallback_policy.evaluate(sample.fallback_input);
        self.cursor_seq = self.cursor_seq.wrapping_add(1);
        let seq = self.cursor_seq;

        let mut flags = CursorStateFlags::empty();
        if sample.relative_mode {
            flags |= CursorStateFlags::RELATIVE_MODE;
        }

        if fallback.hide_client_local_cursor {
            flags |= CursorStateFlags::SOFTWARE_FALLBACK;
            let state = CursorStatePacket {
                shape_id: [0u8; 16],
                norm_x: sample.norm_x,
                norm_y: sample.norm_y,
                hotspot_x: 0,
                hotspot_y: 0,
                display_index: sample.display_index,
                flags: flags.bits(),
            };
            return Ok(HostCursorEmit::StateOnly {
                frame: CursorStateWireFrame {
                    cursor_seq: seq,
                    state,
                },
                fallback,
            });
        }

        if sample.visible {
            flags |= CursorStateFlags::VISIBLE;
        }

        let expected = expected_raw_pixel_bytes(
            sample.format,
            sample.width,
            sample.height,
            sample.hotspot_x,
            sample.hotspot_y,
        )?;
        if sample.raw_pixels.len() != expected {
            return Err(CursorCacheError::PixelLengthMismatch {
                expected,
                actual: sample.raw_pixels.len(),
            });
        }

        let shape_id = compute_cursor_shape_id(
            sample.format,
            sample.width,
            sample.height,
            sample.hotspot_x,
            sample.hotspot_y,
            sample.raw_pixels,
        );

        if self.cache.get(&shape_id).is_some() {
            flags |= CursorStateFlags::SHAPE_CACHED;
            let state = CursorStatePacket {
                shape_id,
                norm_x: sample.norm_x,
                norm_y: sample.norm_y,
                hotspot_x: sample.hotspot_x,
                hotspot_y: sample.hotspot_y,
                display_index: sample.display_index,
                flags: flags.bits(),
            };
            return Ok(HostCursorEmit::StateOnly {
                frame: CursorStateWireFrame {
                    cursor_seq: seq,
                    state,
                },
                fallback,
            });
        }

        // Cache miss: LZ4-compress, record in Host's 64-slot LRU cache, and select transport.
        let shape_def = compress_cursor_shape(
            sample.format,
            sample.width,
            sample.height,
            sample.hotspot_x,
            sample.hotspot_y,
            sample.raw_pixels,
        )?;
        let evicted_shape_id = self.cache.insert(CachedCursorShape {
            shape_id,
            format: sample.format,
            width: sample.width,
            height: sample.height,
            hotspot_x: sample.hotspot_x,
            hotspot_y: sample.hotspot_y,
            raw_pixels: Vec::new(), // Host only tracks shape_id metadata to keep RAM minimal.
        });

        let wire_size_if_single_chunk = CURSOR_CHUNK_HEADER_BYTES + shape_def.pixel_data.len();
        let transport = if wire_size_if_single_chunk <= CURSOR_INLINE_WIRE_MAX_BYTES {
            let chunks =
                split_cursor_shape_chunks(&shape_def, sample.pos_x, sample.pos_y, seq)?;
            CursorShapeTransport::Channel0x03Chunks(chunks)
        } else {
            let reliable_frame = encode_cursor_shape_def_frame(&shape_def)?;
            CursorShapeTransport::Channel0x04Reliable(reliable_frame)
        };

        let state = CursorStatePacket {
            shape_id,
            norm_x: sample.norm_x,
            norm_y: sample.norm_y,
            hotspot_x: sample.hotspot_x,
            hotspot_y: sample.hotspot_y,
            display_index: sample.display_index,
            flags: flags.bits(),
        };

        Ok(HostCursorEmit::ShapeAndState {
            frame: CursorStateWireFrame {
                cursor_seq: seq,
                state,
            },
            shape_def,
            transport,
            evicted_shape_id,
            fallback,
        })
    }
}
