use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Error as IoError, ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{BufMut, BytesMut};
use memmap2::Mmap;
use zb_net::NetworkPathEvent;
use zb_proto::{
    ControlFrameType, ControlStreamHeader, INITIAL_UDP_MTU_PAYLOAD, PathProfile,
};

use crate::contract::{
    FileChunkMeta, FileTransferEngine, FileTransferMeta, TRANSFER_CHUNK_SIZE, TransferError,
};
use crate::imp::egress_scheduler::{
    BandwidthBudget, SharedBulkRateController, WAN_CONTENTION_PAUSE_US,
};
use crate::imp::path_guard::{resolve_safe_destination, sanitize_relative_path};

/// First `0x04` stream ID reserved for concurrent file transfers (`stream_id >= 0x0100`).
pub const FILE_STREAM_ID_BASE: u16 = 0x0100;
/// Size of `zb_proto::ControlStreamHeader` in bytes.
pub const CONTROL_STREAM_HEADER_BYTES: usize = 16;
/// Maximum `0x04` segment payload to keep single UDP packets below `INITIAL_UDP_MTU_PAYLOAD`.
pub const MAX_CONTROL_SEGMENT_PAYLOAD: usize =
    INITIAL_UDP_MTU_PAYLOAD - CONTROL_STREAM_HEADER_BYTES;
/// Maximum number of chunks tracked simultaneously in the sliding window (matches 64-bit SACK).
pub const MAX_SLIDING_WINDOW_CHUNKS: usize = 64;
/// Default sliding window width in chunks.
pub const DEFAULT_SLIDING_WINDOW_CHUNKS: usize = 32;
/// Default initial retransmission timeout for `0x04` ARQ chunks.
pub const DEFAULT_ARQ_RTO: Duration = Duration::from_millis(200);
/// Maximum exponential backoff retransmission timeout.
pub const MAX_ARQ_RTO: Duration = Duration::from_secs(4);

/// Hard upper bound on chunks per single file transfer (4,194,304 * 64 KiB = 256 GiB; bitmap <= 512 KiB).
pub const MAX_TRANSFER_CHUNKS: u32 = 4_194_304;
/// Maximum supported single file byte length (`256 GiB`).
pub const MAX_TRANSFER_BYTES: u64 = (MAX_TRANSFER_CHUNKS as u64) * (TRANSFER_CHUNK_SIZE as u64);
/// Maximum valid `.zbbitmap` file byte length (`96 B header + 512 KiB bitset`).
pub const MAX_BITMAP_FILE_BYTES: usize =
    BITMAP_HEADER_BYTES + (MAX_TRANSFER_CHUNKS as usize).div_ceil(8);
/// Maximum number of out-of-order `0x04` segments buffered inside `ControlStreamReassembler`.
pub const MAX_PENDING_SEGMENTS: usize = 512;
/// Maximum byte length of a single frame assembled inside `ControlStreamReassembler`.
pub const MAX_REASSEMBLER_BUFFER_BYTES: usize = 13 + MAX_BITMAP_FILE_BYTES;

const BITMAP_MAGIC: [u8; 4] = *b"ZBBM";
const BITMAP_VERSION: u16 = 1;
const BITMAP_HEADER_BYTES: usize = 96;
const BITMAP_SYNC_INTERVAL_CHUNKS: u32 = 16;

const MAX_FILENAME_BYTES: usize = 255;
/// Reserved suffix room for `.{transfer_id:016x}.zbbitmap.tmp` (`1 + 16 + 9 + 4 = 30` bytes).
const STAGING_MAX_SUFFIX_BYTES: usize = 30;
const STAGING_DIRECT_PREFIX_MAX: usize = MAX_FILENAME_BYTES - STAGING_MAX_SUFFIX_BYTES;
/// When truncating long filenames, reserve 9 bytes for `_{8-hex-hash}` collision breaker.
const STAGING_HASHED_PREFIX_MAX: usize = STAGING_DIRECT_PREFIX_MAX - 9;

const WIRE_OP_OFFER: u8 = 0x01;
const WIRE_OP_RESUME_BITMAP: u8 = 0x02;
const WIRE_OP_CHUNK_DATA: u8 = 0x03;
const WIRE_OP_SACK_ACK: u8 = 0x04;
const WIRE_OP_CANCEL: u8 = 0x05;
const WIRE_OP_COMPLETE: u8 = 0x06;

const ARQ_CMD_DATA: u8 = 0x01;
const ARQ_CMD_DATA_FIN: u8 = 0x02;

/// Rejects any path that currently resolves to a symbolic link.
fn reject_if_symlink(path: &Path) -> Result<(), TransferError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(TransferError::PathTraversalBlocked(
            format!("symlink staging path rejected: {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(TransferError::Io(err)),
    }
}

#[cfg(unix)]
fn apply_no_follow(opts: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    const O_NOFOLLOW_FLAG: i32 = 0x0100;

    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "aarch64", target_arch = "arm")
    ))]
    const O_NOFOLLOW_FLAG: i32 = 0x10000;

    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(target_arch = "aarch64", target_arch = "arm"))
    ))]
    const O_NOFOLLOW_FLAG: i32 = 0x20000;

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    )))]
    const O_NOFOLLOW_FLAG: i32 = 0;

    if O_NOFOLLOW_FLAG != 0 {
        opts.custom_flags(O_NOFOLLOW_FLAG);
    }
}

#[cfg(not(unix))]
fn apply_no_follow(_opts: &mut OpenOptions) {}

#[cfg(unix)]
fn is_symlink_loop_error(err: &IoError) -> bool {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    const ELOOP_CODE: i32 = 62;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const ELOOP_CODE: i32 = 40;

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    )))]
    const ELOOP_CODE: i32 = -1;

    ELOOP_CODE > 0 && err.raw_os_error() == Some(ELOOP_CODE)
}

#[cfg(not(unix))]
fn is_symlink_loop_error(_err: &IoError) -> bool {
    false
}

/// Opens a file with `reject_if_symlink` + kernel `O_NOFOLLOW` (on Unix), converting symlink
/// traversal errors (`ELOOP`) into `TransferError::PathTraversalBlocked`.
fn open_no_follow(path: &Path, opts: &mut OpenOptions) -> Result<File, TransferError> {
    reject_if_symlink(path)?;
    apply_no_follow(opts);
    opts.open(path).map_err(|err| {
        if is_symlink_loop_error(&err) {
            TransferError::PathTraversalBlocked(format!(
                "symlink refused by O_NOFOLLOW: {}",
                path.display()
            ))
        } else {
            TransferError::Io(err)
        }
    })
}

fn validate_chunk_count_bound(total_chunks: u32) -> Result<(), TransferError> {
    if total_chunks > MAX_TRANSFER_CHUNKS {
        return Err(TransferError::Io(IoError::new(
            ErrorKind::InvalidInput,
            format!(
                "total_chunks {total_chunks} exceeds MAX_TRANSFER_CHUNKS ({MAX_TRANSFER_CHUNKS})"
            ),
        )));
    }
    Ok(())
}

/// Computes the exact number of 64 KB chunks required for a file of `total_bytes`.
/// Empty files (`0` bytes) require `0` chunks. Rejects files exceeding `MAX_TRANSFER_BYTES`.
pub fn compute_total_chunks(total_bytes: u64) -> Result<u32, TransferError> {
    if total_bytes == 0 {
        return Ok(0);
    }
    if total_bytes > MAX_TRANSFER_BYTES {
        return Err(TransferError::Io(IoError::new(
            ErrorKind::InvalidInput,
            format!(
                "file size {total_bytes} exceeds MAX_TRANSFER_BYTES ({MAX_TRANSFER_BYTES})"
            ),
        )));
    }
    let chunks = total_bytes.div_ceil(TRANSFER_CHUNK_SIZE as u64);
    let chunks_u32 = u32::try_from(chunks).map_err(|_| {
        TransferError::Io(IoError::new(
            ErrorKind::InvalidInput,
            "file exceeds maximum supported chunk count",
        ))
    })?;
    validate_chunk_count_bound(chunks_u32)?;
    Ok(chunks_u32)
}

/// Computes the expected byte length of `chunk_idx` within a file of `total_bytes`.
pub fn expected_chunk_len(total_bytes: u64, total_chunks: u32, chunk_idx: u32) -> Option<u32> {
    if chunk_idx >= total_chunks || total_chunks == 0 || total_bytes == 0 {
        return None;
    }
    if chunk_idx + 1 < total_chunks {
        Some(TRANSFER_CHUNK_SIZE as u32)
    } else {
        let rem = total_bytes % (TRANSFER_CHUNK_SIZE as u64);
        if rem == 0 {
            Some(TRANSFER_CHUNK_SIZE as u32)
        } else {
            Some(rem as u32)
        }
    }
}

/// Computes the whole-file BLAKE3 digest, using zero-copy `memmap2` for non-empty files
/// and skipping `Mmap::map` entirely for 0-byte files.
pub fn compute_file_blake3(path: &Path) -> Result<(u64, [u8; 32]), TransferError> {
    let file = File::open(path)?;
    let total_bytes = file.metadata()?.len();
    if total_bytes == 0 {
        return Ok((0, *blake3::hash(&[]).as_bytes()));
    }

    // SAFETY: `file` is opened read-only and verified non-empty (`total_bytes > 0`) so the OS
    // mapping succeeds without EINVAL. The mapping is strictly read-only and dropped before
    // this function returns; callers ensure the source file is not concurrently truncated in place.
    let mmap = unsafe { Mmap::map(&file)? };
    let digest = *blake3::hash(&mmap[..]).as_bytes();
    Ok((mmap.len() as u64, digest))
}

/// Builds a validated `FileTransferMeta` for a local source file using sanitized relative path
/// and zero-copy BLAKE3 hashing.
pub fn build_file_transfer_meta(
    transfer_id: u64,
    raw_rel_path: &str,
    source_path: &Path,
) -> Result<FileTransferMeta, TransferError> {
    let sanitized_rel_path = sanitize_relative_path(raw_rel_path)?;
    let (total_bytes, file_blake3) = compute_file_blake3(source_path)?;
    let total_chunks = compute_total_chunks(total_bytes)?;
    Ok(FileTransferMeta {
        transfer_id,
        sanitized_rel_path,
        total_bytes,
        total_chunks,
        file_blake3,
    })
}

/// Compact `u64`-word bitset bounded by `MAX_TRANSFER_CHUNKS` (8x smaller than `Vec<bool>`).
#[derive(Debug, Clone)]
struct ChunkBitset {
    total_bits: u32,
    words: Vec<u64>,
}

impl ChunkBitset {
    fn new(total_bits: u32) -> Result<Self, TransferError> {
        validate_chunk_count_bound(total_bits)?;
        let word_count = (total_bits as usize).div_ceil(64);
        Ok(Self {
            total_bits,
            words: vec![0u64; word_count],
        })
    }

    #[inline]
    fn is_set(&self, idx: u32) -> bool {
        if idx >= self.total_bits {
            return false;
        }
        let word_idx = (idx / 64) as usize;
        let bit_mask = 1u64 << (idx % 64);
        self.words
            .get(word_idx)
            .is_some_and(|word| (*word & bit_mask) != 0)
    }

    #[inline]
    fn set(&mut self, idx: u32) {
        if idx >= self.total_bits {
            return;
        }
        let word_idx = (idx / 64) as usize;
        let bit_mask = 1u64 << (idx % 64);
        if let Some(word) = self.words.get_mut(word_idx) {
            *word |= bit_mask;
        }
    }
}

/// Persistent `.zbbitmap` resume bitset with magic header, O(1) completion counter, and
/// BLAKE3 integrity protection. Each bit tracks one verified 64 KB chunk (`TRANSFER_CHUNK_SIZE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferBitmap {
    pub transfer_id: u64,
    pub total_bytes: u64,
    pub total_chunks: u32,
    pub file_blake3: [u8; 32],
    completed_count: u32,
    bitset: Vec<u8>,
}

impl TransferBitmap {
    pub fn new(meta: &FileTransferMeta) -> Result<Self, TransferError> {
        let expected = compute_total_chunks(meta.total_bytes)?;
        if meta.total_chunks != expected {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidInput,
                "TransferBitmap total_chunks disagrees with total_bytes",
            )));
        }
        validate_chunk_count_bound(meta.total_chunks)?;
        let byte_len = (meta.total_chunks as usize).div_ceil(8);
        Ok(Self {
            transfer_id: meta.transfer_id,
            total_bytes: meta.total_bytes,
            total_chunks: meta.total_chunks,
            file_blake3: meta.file_blake3,
            completed_count: 0,
            bitset: vec![0u8; byte_len],
        })
    }

    pub fn matches_meta(&self, meta: &FileTransferMeta) -> bool {
        self.transfer_id == meta.transfer_id
            && self.total_bytes == meta.total_bytes
            && self.total_chunks == meta.total_chunks
            && self.file_blake3 == meta.file_blake3
    }

    #[inline]
    pub fn is_set(&self, chunk_idx: u32) -> bool {
        if chunk_idx >= self.total_chunks {
            return false;
        }
        let byte_idx = (chunk_idx / 8) as usize;
        let bit_mask = 1u8 << (chunk_idx % 8);
        self.bitset
            .get(byte_idx)
            .is_some_and(|byte| (byte & bit_mask) != 0)
    }

    #[inline]
    pub fn set(&mut self, chunk_idx: u32) {
        if chunk_idx >= self.total_chunks {
            return;
        }
        let byte_idx = (chunk_idx / 8) as usize;
        let bit_mask = 1u8 << (chunk_idx % 8);
        if let Some(byte) = self.bitset.get_mut(byte_idx) {
            if (*byte & bit_mask) == 0 {
                *byte |= bit_mask;
                self.completed_count = self.completed_count.saturating_add(1);
            }
        }
    }

    /// Returns the number of completed chunks in strict `O(1)` time.
    #[inline]
    pub fn completed_chunks(&self) -> u32 {
        self.completed_count
    }

    /// Returns `true` when all chunks are verified in strict `O(1)` time.
    #[inline]
    pub fn is_complete(&self) -> bool {
        self.completed_count == self.total_chunks
    }

    pub fn missing_chunks(&self) -> Vec<u32> {
        let mut missing = Vec::with_capacity(
            self.total_chunks.saturating_sub(self.completed_count) as usize,
        );
        for chunk_idx in 0..self.total_chunks {
            if !self.is_set(chunk_idx) {
                missing.push(chunk_idx);
            }
        }
        missing
    }

    /// Encodes the bitmap into a self-verifying binary `.zbbitmap` payload.
    pub fn encode(&self) -> Result<Vec<u8>, TransferError> {
        validate_chunk_count_bound(self.total_chunks)?;
        let bitset_len_u32 = u32::try_from(self.bitset.len()).map_err(|_| {
            TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "bitmap bitset length exceeds u32::MAX",
            ))
        })?;

        let mut prefix = BytesMut::with_capacity(64);
        prefix.put_slice(&BITMAP_MAGIC);
        prefix.put_u16_le(BITMAP_VERSION);
        prefix.put_u16_le(0);
        prefix.put_u64_le(self.transfer_id);
        prefix.put_u64_le(self.total_bytes);
        prefix.put_u32_le(self.total_chunks);
        prefix.put_u32_le(bitset_len_u32);
        prefix.put_slice(&self.file_blake3);

        let mut hasher = blake3::Hasher::new();
        hasher.update(&prefix);
        hasher.update(&self.bitset);
        let integrity_hash = hasher.finalize();

        let mut out = BytesMut::with_capacity(BITMAP_HEADER_BYTES + self.bitset.len());
        out.put_slice(&prefix);
        out.put_slice(integrity_hash.as_bytes());
        out.put_slice(&self.bitset);
        Ok(out.to_vec())
    }

    /// Decodes and cryptographically verifies a `.zbbitmap` payload with strict OOM bounds.
    pub fn decode(data: &[u8]) -> Result<Self, TransferError> {
        if data.len() < BITMAP_HEADER_BYTES {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::UnexpectedEof,
                "truncated .zbbitmap header",
            )));
        }
        if data.len() > MAX_BITMAP_FILE_BYTES {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                format!(
                    ".zbbitmap payload exceeds MAX_BITMAP_FILE_BYTES ({MAX_BITMAP_FILE_BYTES})"
                ),
            )));
        }
        if data[0..4] != BITMAP_MAGIC {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "invalid .zbbitmap magic",
            )));
        }
        let version = read_u16_le(data, 4)?;
        if version != BITMAP_VERSION {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                format!("unsupported .zbbitmap version {version}"),
            )));
        }

        let transfer_id = read_u64_le(data, 8)?;
        let total_bytes = read_u64_le(data, 16)?;
        let total_chunks = read_u32_le(data, 24)?;
        let bitset_len = read_u32_le(data, 28)? as usize;

        validate_chunk_count_bound(total_chunks)?;
        let expected_chunks = compute_total_chunks(total_bytes)?;
        if total_chunks != expected_chunks {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                ".zbbitmap total_chunks disagrees with total_bytes",
            )));
        }
        let expected_bitset_len = (total_chunks as usize).div_ceil(8);
        if bitset_len != expected_bitset_len || data.len() != BITMAP_HEADER_BYTES + bitset_len {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                ".zbbitmap bitset length mismatch",
            )));
        }

        let mut file_blake3 = [0u8; 32];
        file_blake3.copy_from_slice(&data[32..64]);

        let mut stored_integrity = [0u8; 32];
        stored_integrity.copy_from_slice(&data[64..96]);

        let bitset = data[96..96 + bitset_len].to_vec();

        // Reject stray padding bits beyond `total_chunks` so `count_ones()` is exact.
        let rem_bits = total_chunks % 8;
        if rem_bits != 0 {
            if let Some(last_byte) = bitset.last() {
                let valid_mask = (1u8 << rem_bits) - 1;
                if (*last_byte & !valid_mask) != 0 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        ".zbbitmap contains non-zero trailing padding bits",
                    )));
                }
            }
        }

        let mut hasher = blake3::Hasher::new();
        hasher.update(&data[0..64]);
        hasher.update(&bitset);
        let computed = *hasher.finalize().as_bytes();
        if computed != stored_integrity {
            return Err(TransferError::HashMismatch { chunk_idx: 0 });
        }

        let completed_count: u32 = bitset.iter().map(|byte| byte.count_ones()).sum();
        Ok(Self {
            transfer_id,
            total_bytes,
            total_chunks,
            file_blake3,
            completed_count,
            bitset,
        })
    }

    /// Atomically persists the `.zbbitmap` file via temporary sibling write + `sync_data` + rename,
    /// blocking symlinks on both the temporary and final bitmap paths.
    pub fn save_atomic(&self, path: &Path) -> Result<(), TransferError> {
        self.save_atomic_with_sync(path, true)
    }

    fn save_atomic_with_sync(&self, path: &Path, sync_data: bool) -> Result<(), TransferError> {
        reject_if_symlink(path)?;
        let encoded = self.encode()?;
        let tmp_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => format!("{name}.tmp"),
            None => {
                return Err(TransferError::Io(IoError::new(
                    ErrorKind::InvalidInput,
                    "invalid bitmap path without filename",
                )));
            }
        };
        let tmp_path = path.with_file_name(tmp_name);
        {
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            let mut file = open_no_follow(&tmp_path, &mut opts)?;
            file.write_all(&encoded)?;
            if sync_data {
                file.sync_data()?;
            }
        }
        reject_if_symlink(path)?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Loads and verifies a `.zbbitmap` file, rejecting symlinks and oversized files before reading.
    pub fn load(path: &Path) -> Result<Self, TransferError> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        let mut file = open_no_follow(path, &mut opts)?;
        let len = file.metadata()?.len();
        if len > MAX_BITMAP_FILE_BYTES as u64 {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                format!(
                    ".zbbitmap file size {len} exceeds MAX_BITMAP_FILE_BYTES ({MAX_BITMAP_FILE_BYTES})"
                ),
            )));
        }
        let mut bytes = Vec::with_capacity(len as usize);
        std::io::Read::read_to_end(&mut file, &mut bytes)?;
        Self::decode(&bytes)
    }
}

/// Compact little-endian binary wire frames carried over `0x04` file transfer streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileWireFrame {
    TransferOffer(FileTransferMeta),
    ResumeBitmap {
        transfer_id: u64,
        bitmap_bytes: Vec<u8>,
    },
    ChunkData {
        meta: FileChunkMeta,
        data: Vec<u8>,
    },
    SackAck {
        transfer_id: u64,
        base_chunk_idx: u32,
        sack_mask: u64,
    },
    TransferCancel {
        transfer_id: u64,
        reason_code: u8,
    },
    TransferComplete {
        transfer_id: u64,
        file_blake3: [u8; 32],
    },
}

impl FileWireFrame {
    /// Encodes this frame into a compact binary representation (no JSON).
    pub fn encode(&self) -> Result<Vec<u8>, TransferError> {
        match self {
            Self::TransferOffer(meta) => {
                validate_chunk_count_bound(meta.total_chunks)?;
                let path_bytes = meta.sanitized_rel_path.as_bytes();
                let path_len = u16::try_from(path_bytes.len()).map_err(|_| {
                    TransferError::PathTraversalBlocked(
                        "relative path exceeds u16 wire length".to_string(),
                    )
                })?;
                let mut buf = BytesMut::with_capacity(55 + path_bytes.len());
                buf.put_u8(WIRE_OP_OFFER);
                buf.put_u64_le(meta.transfer_id);
                buf.put_u64_le(meta.total_bytes);
                buf.put_u32_le(meta.total_chunks);
                buf.put_slice(&meta.file_blake3);
                buf.put_u16_le(path_len);
                buf.put_slice(path_bytes);
                Ok(buf.to_vec())
            }
            Self::ResumeBitmap {
                transfer_id,
                bitmap_bytes,
            } => {
                if bitmap_bytes.len() > MAX_BITMAP_FILE_BYTES {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidInput,
                        "resume bitmap exceeds MAX_BITMAP_FILE_BYTES",
                    )));
                }
                let len = u32::try_from(bitmap_bytes.len()).map_err(|_| {
                    TransferError::Io(IoError::new(
                        ErrorKind::InvalidInput,
                        "resume bitmap exceeds u32 wire length",
                    ))
                })?;
                let mut buf = BytesMut::with_capacity(13 + bitmap_bytes.len());
                buf.put_u8(WIRE_OP_RESUME_BITMAP);
                buf.put_u64_le(*transfer_id);
                buf.put_u32_le(len);
                buf.put_slice(bitmap_bytes);
                Ok(buf.to_vec())
            }
            Self::ChunkData { meta, data } => {
                if data.len() != meta.chunk_len as usize || data.len() > TRANSFER_CHUNK_SIZE {
                    return Err(TransferError::HashMismatch {
                        chunk_idx: meta.chunk_idx,
                    });
                }
                let mut buf = BytesMut::with_capacity(49 + data.len());
                buf.put_u8(WIRE_OP_CHUNK_DATA);
                buf.put_u64_le(meta.transfer_id);
                buf.put_u32_le(meta.chunk_idx);
                buf.put_u32_le(meta.chunk_len);
                buf.put_slice(&meta.chunk_blake3);
                buf.put_slice(data);
                Ok(buf.to_vec())
            }
            Self::SackAck {
                transfer_id,
                base_chunk_idx,
                sack_mask,
            } => {
                let mut buf = BytesMut::with_capacity(21);
                buf.put_u8(WIRE_OP_SACK_ACK);
                buf.put_u64_le(*transfer_id);
                buf.put_u32_le(*base_chunk_idx);
                buf.put_u64_le(*sack_mask);
                Ok(buf.to_vec())
            }
            Self::TransferCancel {
                transfer_id,
                reason_code,
            } => {
                let mut buf = BytesMut::with_capacity(10);
                buf.put_u8(WIRE_OP_CANCEL);
                buf.put_u64_le(*transfer_id);
                buf.put_u8(*reason_code);
                Ok(buf.to_vec())
            }
            Self::TransferComplete {
                transfer_id,
                file_blake3,
            } => {
                let mut buf = BytesMut::with_capacity(41);
                buf.put_u8(WIRE_OP_COMPLETE);
                buf.put_u64_le(*transfer_id);
                buf.put_slice(file_blake3);
                Ok(buf.to_vec())
            }
        }
    }

    /// Decodes a compact binary `FileWireFrame` with strict OOM, length, and path validation.
    pub fn decode(data: &[u8]) -> Result<Self, TransferError> {
        let op = *data.first().ok_or_else(|| {
            TransferError::Io(IoError::new(
                ErrorKind::UnexpectedEof,
                "empty file transfer wire frame",
            ))
        })?;

        match op {
            WIRE_OP_OFFER => {
                if data.len() < 55 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::UnexpectedEof,
                        "truncated TransferOffer frame",
                    )));
                }
                let transfer_id = read_u64_le(data, 1)?;
                let total_bytes = read_u64_le(data, 9)?;
                let total_chunks = read_u32_le(data, 17)?;
                validate_chunk_count_bound(total_chunks)?;
                let expected_chunks = compute_total_chunks(total_bytes)?;
                if total_chunks != expected_chunks {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "TransferOffer total_chunks disagrees with total_bytes",
                    )));
                }
                let mut file_blake3 = [0u8; 32];
                file_blake3.copy_from_slice(&data[21..53]);
                let path_len = read_u16_le(data, 53)? as usize;
                if data.len() != 55 + path_len {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "TransferOffer path length mismatch",
                    )));
                }
                let raw_path = std::str::from_utf8(&data[55..55 + path_len]).map_err(|_| {
                    TransferError::PathTraversalBlocked(
                        "non-UTF8 path in TransferOffer".to_string(),
                    )
                })?;
                let sanitized_rel_path = sanitize_relative_path(raw_path)?;
                Ok(Self::TransferOffer(FileTransferMeta {
                    transfer_id,
                    sanitized_rel_path,
                    total_bytes,
                    total_chunks,
                    file_blake3,
                }))
            }
            WIRE_OP_RESUME_BITMAP => {
                if data.len() < 13 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::UnexpectedEof,
                        "truncated ResumeBitmap frame",
                    )));
                }
                let transfer_id = read_u64_le(data, 1)?;
                let len = read_u32_le(data, 9)? as usize;
                if len > MAX_BITMAP_FILE_BYTES || data.len() != 13 + len {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "ResumeBitmap length invalid or exceeds MAX_BITMAP_FILE_BYTES",
                    )));
                }
                Ok(Self::ResumeBitmap {
                    transfer_id,
                    bitmap_bytes: data[13..13 + len].to_vec(),
                })
            }
            WIRE_OP_CHUNK_DATA => {
                if data.len() < 49 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::UnexpectedEof,
                        "truncated ChunkData frame",
                    )));
                }
                let transfer_id = read_u64_le(data, 1)?;
                let chunk_idx = read_u32_le(data, 9)?;
                let chunk_len = read_u32_le(data, 13)?;
                if (chunk_len as usize) > TRANSFER_CHUNK_SIZE
                    || data.len() != 49 + (chunk_len as usize)
                {
                    return Err(TransferError::HashMismatch { chunk_idx });
                }
                let mut chunk_blake3 = [0u8; 32];
                chunk_blake3.copy_from_slice(&data[17..49]);
                Ok(Self::ChunkData {
                    meta: FileChunkMeta {
                        transfer_id,
                        chunk_idx,
                        chunk_len,
                        chunk_blake3,
                    },
                    data: data[49..49 + (chunk_len as usize)].to_vec(),
                })
            }
            WIRE_OP_SACK_ACK => {
                if data.len() != 21 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "invalid SackAck frame length",
                    )));
                }
                Ok(Self::SackAck {
                    transfer_id: read_u64_le(data, 1)?,
                    base_chunk_idx: read_u32_le(data, 9)?,
                    sack_mask: read_u64_le(data, 13)?,
                })
            }
            WIRE_OP_CANCEL => {
                if data.len() != 10 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "invalid TransferCancel frame length",
                    )));
                }
                Ok(Self::TransferCancel {
                    transfer_id: read_u64_le(data, 1)?,
                    reason_code: data[9],
                })
            }
            WIRE_OP_COMPLETE => {
                if data.len() != 41 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "invalid TransferComplete frame length",
                    )));
                }
                let mut file_blake3 = [0u8; 32];
                file_blake3.copy_from_slice(&data[9..41]);
                Ok(Self::TransferComplete {
                    transfer_id: read_u64_le(data, 1)?,
                    file_blake3,
                })
            }
            _ => Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "unknown FileWireFrame opcode",
            ))),
        }
    }
}

/// Encodes a 16-byte `zb_proto::ControlStreamHeader` + payload into a single `0x04` segment.
pub fn encode_control_segment(
    header: &ControlStreamHeader,
    payload: &[u8],
) -> Result<Vec<u8>, TransferError> {
    if payload.len() != header.payload_len as usize || payload.len() > MAX_CONTROL_SEGMENT_PAYLOAD {
        return Err(TransferError::Io(IoError::new(
            ErrorKind::InvalidInput,
            "control segment payload length mismatch or exceeds MTU limit",
        )));
    }
    let mut out = BytesMut::with_capacity(CONTROL_STREAM_HEADER_BYTES + payload.len());
    out.put_u32_le(header.conv_seq);
    out.put_u32_le(header.unacked_sn);
    out.put_u16_le(header.stream_id);
    out.put_u16_le(header.wnd);
    out.put_u16_le(header.payload_len);
    out.put_u8(header.arq_cmd);
    out.put_u8(header.frame_type);
    out.put_slice(payload);
    Ok(out.to_vec())
}

/// Decodes a single `0x04` segment into its 16-byte `ControlStreamHeader` and payload slice.
pub fn decode_control_segment(segment: &[u8]) -> Result<(ControlStreamHeader, &[u8]), TransferError> {
    if segment.len() < CONTROL_STREAM_HEADER_BYTES {
        return Err(TransferError::Io(IoError::new(
            ErrorKind::UnexpectedEof,
            "truncated ControlStreamHeader segment",
        )));
    }
    let header = ControlStreamHeader {
        conv_seq: read_u32_le(segment, 0)?,
        unacked_sn: read_u32_le(segment, 4)?,
        stream_id: read_u16_le(segment, 8)?,
        wnd: read_u16_le(segment, 10)?,
        payload_len: read_u16_le(segment, 12)?,
        arq_cmd: segment[14],
        frame_type: segment[15],
    };
    let payload_len = header.payload_len as usize;
    if segment.len() != CONTROL_STREAM_HEADER_BYTES + payload_len {
        return Err(TransferError::Io(IoError::new(
            ErrorKind::InvalidData,
            "control segment byte length does not match header.payload_len",
        )));
    }
    Ok((header, &segment[CONTROL_STREAM_HEADER_BYTES..]))
}

/// Packetizes arbitrary `FileWireFrame` payloads into MTU-safe `0x04` `ControlStreamHeader` segments.
#[derive(Debug)]
pub struct ControlStreamPacketizer {
    stream_id: u16,
    next_conv_seq: u32,
}

impl ControlStreamPacketizer {
    pub fn new(stream_id: u16) -> Self {
        Self {
            stream_id,
            next_conv_seq: 0,
        }
    }

    pub fn with_initial_seq(stream_id: u16, initial_seq: u32) -> Self {
        Self {
            stream_id,
            next_conv_seq: initial_seq,
        }
    }

    /// Splits a `FileWireFrame` into one or more `0x04` segments each `<= INITIAL_UDP_MTU_PAYLOAD`.
    pub fn packetize_frame(
        &mut self,
        frame: &FileWireFrame,
        unacked_sn: u32,
        wnd: u16,
    ) -> Result<Vec<Vec<u8>>, TransferError> {
        let raw = frame.encode()?;
        let chunks: Vec<&[u8]> = if raw.is_empty() {
            vec![&[][..]]
        } else {
            raw.chunks(MAX_CONTROL_SEGMENT_PAYLOAD).collect()
        };

        let last_idx = chunks.len().saturating_sub(1);
        let mut segments = Vec::with_capacity(chunks.len());

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let payload_len = u16::try_from(chunk.len()).map_err(|_| {
                TransferError::Io(IoError::new(
                    ErrorKind::InvalidInput,
                    "segment payload exceeds u16::MAX",
                ))
            })?;
            let header = ControlStreamHeader {
                conv_seq: self.next_conv_seq,
                unacked_sn,
                stream_id: self.stream_id,
                wnd,
                payload_len,
                arq_cmd: if idx == last_idx {
                    ARQ_CMD_DATA_FIN
                } else {
                    ARQ_CMD_DATA
                },
                frame_type: ControlFrameType::FileTransferChunk as u8,
            };
            self.next_conv_seq = self.next_conv_seq.wrapping_add(1);
            segments.push(encode_control_segment(&header, chunk)?);
        }
        Ok(segments)
    }
}

/// Bounded, wrap-safe reassembler for out-of-order `0x04` `ControlStreamHeader` segments.
#[derive(Debug)]
pub struct ControlStreamReassembler {
    expected_stream_id: u16,
    next_expected_seq: u32,
    pending_segments: HashMap<u32, (u8, Vec<u8>)>,
    assembling_buf: Vec<u8>,
}

impl ControlStreamReassembler {
    pub fn new(expected_stream_id: u16) -> Self {
        Self::with_initial_seq(expected_stream_id, 0)
    }

    pub fn with_initial_seq(expected_stream_id: u16, initial_seq: u32) -> Self {
        Self {
            expected_stream_id,
            next_expected_seq: initial_seq,
            pending_segments: HashMap::new(),
            assembling_buf: Vec::new(),
        }
    }

    /// Pushes a raw `0x04` segment (may arrive out of order or duplicated) and returns any
    /// newly completed `FileWireFrame`s in strict order.
    pub fn push_segment(&mut self, segment: &[u8]) -> Result<Vec<FileWireFrame>, TransferError> {
        let (header, payload) = decode_control_segment(segment)?;
        if header.stream_id != self.expected_stream_id {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "control segment stream_id mismatch",
            )));
        }
        if header.frame_type != ControlFrameType::FileTransferChunk as u8 {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "unexpected ControlFrameType on file stream",
            )));
        }

        // Wrap-safe sequence comparison: ignore already-delivered duplicates.
        let seq_delta = header.conv_seq.wrapping_sub(self.next_expected_seq) as i32;
        if seq_delta < 0 {
            return Ok(Vec::new());
        }
        // Reject far-future segments beyond the reorder window to prevent memory exhaustion.
        if (seq_delta as usize) >= MAX_PENDING_SEGMENTS {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "control segment sequence exceeds reorder window",
            )));
        }

        if !self.pending_segments.contains_key(&header.conv_seq) {
            if self.pending_segments.len() >= MAX_PENDING_SEGMENTS {
                return Err(TransferError::Io(IoError::new(
                    ErrorKind::InvalidData,
                    "reassembler pending segment buffer full",
                )));
            }
            self.pending_segments
                .insert(header.conv_seq, (header.arq_cmd, payload.to_vec()));
        }

        let mut completed = Vec::new();
        while let Some((arq_cmd, seg_bytes)) = self.pending_segments.remove(&self.next_expected_seq)
        {
            self.next_expected_seq = self.next_expected_seq.wrapping_add(1);
            if self
                .assembling_buf
                .len()
                .saturating_add(seg_bytes.len())
                > MAX_REASSEMBLER_BUFFER_BYTES
            {
                self.assembling_buf.clear();
                return Err(TransferError::Io(IoError::new(
                    ErrorKind::InvalidData,
                    "reassembled frame exceeds MAX_REASSEMBLER_BUFFER_BYTES",
                )));
            }
            self.assembling_buf.extend_from_slice(&seg_bytes);
            if arq_cmd == ARQ_CMD_DATA_FIN {
                // Always clear `assembling_buf` whether decoding succeeds or fails so a malformed
                // frame never poisons subsequent valid frames on the same stream.
                let decode_res = FileWireFrame::decode(&self.assembling_buf);
                self.assembling_buf.clear();
                completed.push(decode_res?);
            }
        }
        Ok(completed)
    }

    pub fn next_expected_seq(&self) -> u32 {
        self.next_expected_seq
    }

    pub fn pending_count(&self) -> usize {
        self.pending_segments.len()
    }
}

#[derive(Debug, Clone)]
struct InFlightChunk {
    sent_at: Instant,
    rto: Duration,
    retransmit_count: u32,
}

/// Chunk-level sliding window sender supporting SACK selective ACKs, timeout retransmission,
/// `.zbbitmap` resume skipping, compact bitset tracking, and transfer cancellation.
#[derive(Debug)]
pub struct SlidingWindowSender {
    total_chunks: u32,
    window_size: usize,
    base_rto: Duration,
    base_chunk_idx: u32,
    next_new_chunk_idx: u32,
    acked: ChunkBitset,
    in_flight: BTreeMap<u32, InFlightChunk>,
    retransmit_count_total: u64,
    cancelled: bool,
}

impl SlidingWindowSender {
    pub fn new(
        total_chunks: u32,
        window_size: usize,
        base_rto: Duration,
        resume_bitmap: Option<&TransferBitmap>,
    ) -> Result<Self, TransferError> {
        let clamped_window = window_size.clamp(1, MAX_SLIDING_WINDOW_CHUNKS);
        let mut acked = ChunkBitset::new(total_chunks)?;
        if let Some(bitmap) = resume_bitmap {
            for idx in 0..total_chunks {
                if bitmap.is_set(idx) {
                    acked.set(idx);
                }
            }
        }
        let mut sender = Self {
            total_chunks,
            window_size: clamped_window,
            base_rto,
            base_chunk_idx: 0,
            next_new_chunk_idx: 0,
            acked,
            in_flight: BTreeMap::new(),
            retransmit_count_total: 0,
            cancelled: false,
        };
        sender.advance_base();
        sender.next_new_chunk_idx = sender.base_chunk_idx;
        Ok(sender)
    }

    pub fn cancel(&mut self) {
        self.cancelled = true;
        self.in_flight.clear();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    pub fn is_complete(&self) -> bool {
        self.base_chunk_idx >= self.total_chunks
    }

    pub fn retransmit_count_total(&self) -> u64 {
        self.retransmit_count_total
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Picks the next chunk to transmit (prioritizing timed-out retransmissions over new chunks).
    pub fn next_chunk_to_send(&mut self, now: Instant) -> Result<Option<u32>, TransferError> {
        if self.cancelled {
            return Err(TransferError::Cancelled);
        }
        if self.is_complete() {
            return Ok(None);
        }

        // 1. Retransmit the earliest timed-out chunk with exponential backoff.
        let timed_out_idx = self
            .in_flight
            .iter()
            .find(|(_, entry)| now.duration_since(entry.sent_at) >= entry.rto)
            .map(|(idx, _)| *idx);

        if let Some(idx) = timed_out_idx {
            if let Some(entry) = self.in_flight.get_mut(&idx) {
                entry.sent_at = now;
                entry.retransmit_count = entry.retransmit_count.saturating_add(1);
                entry.rto = entry.rto.saturating_mul(2).min(MAX_ARQ_RTO);
                self.retransmit_count_total = self.retransmit_count_total.saturating_add(1);
            }
            return Ok(Some(idx));
        }

        // 2. Transmit a fresh un-acked chunk if sliding window capacity permits.
        if self.in_flight.len() >= self.window_size {
            return Ok(None);
        }

        while self.next_new_chunk_idx < self.total_chunks {
            let idx = self.next_new_chunk_idx;
            self.next_new_chunk_idx = self.next_new_chunk_idx.saturating_add(1);
            if !self.acked.is_set(idx) && !self.in_flight.contains_key(&idx) {
                self.in_flight.insert(
                    idx,
                    InFlightChunk {
                        sent_at: now,
                        rto: self.base_rto,
                        retransmit_count: 0,
                    },
                );
                return Ok(Some(idx));
            }
        }

        Ok(None)
    }

    /// Processes a receiver SACK frame (`base_chunk_idx` cumulative + 64-bit `sack_mask`).
    pub fn on_sack(&mut self, base_chunk_idx: u32, sack_mask: u64) -> Result<(), TransferError> {
        if self.cancelled {
            return Err(TransferError::Cancelled);
        }
        let cumulative_end = base_chunk_idx.min(self.total_chunks);
        for idx in self.base_chunk_idx..cumulative_end {
            self.acked.set(idx);
            self.in_flight.remove(&idx);
        }

        for bit in 0..64u32 {
            if (sack_mask & (1u64 << bit)) != 0 {
                let target = base_chunk_idx.saturating_add(1).saturating_add(bit);
                if target < self.total_chunks {
                    self.acked.set(target);
                    self.in_flight.remove(&target);
                }
            }
        }

        self.advance_base();
        if self.next_new_chunk_idx < self.base_chunk_idx {
            self.next_new_chunk_idx = self.base_chunk_idx;
        }
        Ok(())
    }

    fn advance_base(&mut self) {
        while self.base_chunk_idx < self.total_chunks && self.acked.is_set(self.base_chunk_idx) {
            self.in_flight.remove(&self.base_chunk_idx);
            self.base_chunk_idx = self.base_chunk_idx.saturating_add(1);
        }
    }
}

/// Chunk-level sliding window receiver tracking out-of-order arrivals via compact bitset.
#[derive(Debug)]
pub struct SlidingWindowReceiver {
    total_chunks: u32,
    base_chunk_idx: u32,
    received: ChunkBitset,
}

impl SlidingWindowReceiver {
    pub fn new(
        total_chunks: u32,
        existing_bitmap: Option<&TransferBitmap>,
    ) -> Result<Self, TransferError> {
        let mut received = ChunkBitset::new(total_chunks)?;
        if let Some(bitmap) = existing_bitmap {
            for idx in 0..total_chunks {
                if bitmap.is_set(idx) {
                    received.set(idx);
                }
            }
        }
        let mut rx = Self {
            total_chunks,
            base_chunk_idx: 0,
            received,
        };
        rx.advance_base();
        Ok(rx)
    }

    /// Marks `chunk_idx` as received (handles out-of-order and duplicate arrivals) and returns
    /// the updated `(base_chunk_idx, sack_mask)`.
    pub fn on_chunk_received(&mut self, chunk_idx: u32) -> Result<(u32, u64), TransferError> {
        if chunk_idx >= self.total_chunks {
            return Err(TransferError::HashMismatch { chunk_idx });
        }
        self.received.set(chunk_idx);
        self.advance_base();
        Ok(self.current_sack())
    }

    /// Computes `(base_chunk_idx, sack_mask)` where bit `i` in `sack_mask` corresponds to
    /// chunk `base_chunk_idx + 1 + i`.
    pub fn current_sack(&self) -> (u32, u64) {
        let mut mask = 0u64;
        for bit in 0..64u32 {
            let idx = self.base_chunk_idx.saturating_add(1).saturating_add(bit);
            if idx >= self.total_chunks {
                break;
            }
            if self.received.is_set(idx) {
                mask |= 1u64 << bit;
            }
        }
        (self.base_chunk_idx, mask)
    }

    pub fn is_complete(&self) -> bool {
        self.base_chunk_idx >= self.total_chunks
    }

    fn advance_base(&mut self) {
        while self.base_chunk_idx < self.total_chunks && self.received.is_set(self.base_chunk_idx) {
            self.base_chunk_idx = self.base_chunk_idx.saturating_add(1);
        }
    }
}

/// Async transport sink used by `DefaultFileTransferEngine::send_file` to deliver transfer offers
/// and 64 KB chunks over `0x04` (or directly into a peer receiver).
#[async_trait::async_trait]
pub trait FileChunkSink: Send + Sync {
    /// Advertises the transfer metadata; returning `Some(bitmap)` enables immediate resume.
    async fn on_offer(
        &self,
        meta: &FileTransferMeta,
    ) -> Result<Option<TransferBitmap>, TransferError>;

    /// Delivers a single verified 64 KB chunk payload.
    async fn send_chunk(&self, chunk: FileChunkMeta, data: &[u8]) -> Result<(), TransferError>;

    /// Signals completion of the transfer (including 0-byte files) and verifies final integrity.
    async fn on_complete(
        &self,
        transfer_id: u64,
        file_blake3: [u8; 32],
    ) -> Result<(), TransferError>;
}

/// Summary returned when initializing or resuming an inbound file transfer.
#[derive(Debug, Clone)]
pub struct ReceiveSessionInit {
    pub final_path: PathBuf,
    pub bitmap: TransferBitmap,
    pub resumed_from_disk: bool,
    pub already_completed: bool,
}

#[derive(Debug, Clone)]
struct CompletedTransfer {
    final_path: PathBuf,
    file_blake3: [u8; 32],
}

#[derive(Debug)]
struct ActiveReceiveTransfer {
    meta: FileTransferMeta,
    final_path: PathBuf,
    part_path: PathBuf,
    bitmap_path: PathBuf,
    part_file: Option<File>,
    bitmap: TransferBitmap,
    window_rx: SlidingWindowReceiver,
    chunks_since_sync: u32,
    cancelled: bool,
}

impl ActiveReceiveTransfer {
    fn close_and_cleanup_staging(&mut self) {
        self.cancelled = true;
        drop(self.part_file.take());
        cleanup_staging_files(&self.part_path, &self.bitmap_path);
    }

    fn finalize_to_disk(
        &mut self,
        dest_root: &Path,
        err_chunk_idx: u32,
    ) -> Result<CompletedTransfer, TransferError> {
        if let Some(file) = self.part_file.take() {
            file.sync_all()?;
            drop(file);
        }

        let (written_len, actual_file_hash) = match compute_file_blake3(&self.part_path) {
            Ok(pair) => pair,
            Err(err) => {
                self.close_and_cleanup_staging();
                return Err(err);
            }
        };

        if written_len != self.meta.total_bytes || actual_file_hash != self.meta.file_blake3 {
            self.close_and_cleanup_staging();
            return Err(TransferError::HashMismatch {
                chunk_idx: err_chunk_idx,
            });
        }

        // Re-verify safe destination & non-symlink staging before atomic rename (TOCTOU defense).
        let safe_final = match resolve_safe_destination(dest_root, &self.meta.sanitized_rel_path) {
            Ok(path) => path,
            Err(err) => {
                self.close_and_cleanup_staging();
                return Err(err);
            }
        };
        if safe_final != self.final_path {
            self.close_and_cleanup_staging();
            return Err(TransferError::PathTraversalBlocked(format!(
                "destination changed during transfer: expected {}, got {}",
                self.final_path.display(),
                safe_final.display()
            )));
        }
        if let Err(err) = reject_if_symlink(&self.part_path) {
            self.close_and_cleanup_staging();
            return Err(err);
        }

        std::fs::rename(&self.part_path, &safe_final)?;
        let _ = std::fs::remove_file(&self.bitmap_path);

        Ok(CompletedTransfer {
            final_path: safe_final,
            file_blake3: actual_file_hash,
        })
    }
}

enum ReceiveChunkOutcome {
    InProgress,
    Completed(CompletedTransfer),
}

#[derive(Debug)]
struct TransferEngineState {
    active_receives: HashMap<u64, Arc<Mutex<ActiveReceiveTransfer>>>,
    completed_receives: HashMap<u64, CompletedTransfer>,
    cancelled_transfers: HashSet<u64>,
    sender_resume_bitmaps: HashMap<u64, TransferBitmap>,
    sent_chunks_by_transfer: HashMap<u64, u32>,
}

impl TransferEngineState {
    fn new() -> Self {
        Self {
            active_receives: HashMap::new(),
            completed_receives: HashMap::new(),
            cancelled_transfers: HashSet::new(),
            sender_resume_bitmaps: HashMap::new(),
            sent_chunks_by_transfer: HashMap::new(),
        }
    }
}

/// Production `0x04` BLAKE3 64 KB chunked resumable file transfer engine.
///
/// Features:
/// - Path traversal, staging symlink (`O_NOFOLLOW`), and filename-length (`<= 255 B`) enforcement
/// - Hard `MAX_TRANSFER_CHUNKS` OOM protection and `O(1)` `.zbbitmap` completion tracking
/// - Non-blocking `tokio::task::spawn_blocking` disk & `memmap2` I/O with per-transfer locking
/// - Persistent `.zbbitmap` + `.zbpart` crash recovery, whole-file BLAKE3 verification, and atomic rename
/// - `PathProfile`-aware bandwidth limiter (`WanP2p` 30% spare cap with 64 KB/s floor)
pub struct DefaultFileTransferEngine {
    dest_root: PathBuf,
    sink: Option<Arc<dyn FileChunkSink>>,
    rate_controller: SharedBulkRateController,
    start_instant: Instant,
    state: Mutex<TransferEngineState>,
}

impl DefaultFileTransferEngine {
    /// Creates a new file transfer engine writing inbound files strictly under `dest_root`.
    pub fn new(dest_root: PathBuf, sink: Option<Arc<dyn FileChunkSink>>) -> Self {
        let start_instant = Instant::now();
        // Default to LAN 1 Gbps profile until `update_path_profile` provides live link telemetry.
        let rate_controller = SharedBulkRateController::new(
            PathProfile::Lan { fec_ratio_pct: 5 },
            125_000_000,
            0,
            0,
        );
        Self {
            dest_root,
            sink,
            rate_controller,
            start_instant,
            state: Mutex::new(TransferEngineState::new()),
        }
    }

    fn now_us(&self) -> u64 {
        u64::try_from(self.start_instant.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, TransferEngineState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn current_bandwidth_budget(&self) -> BandwidthBudget {
        self.rate_controller.budget(self.now_us())
    }

    /// Subscribes to a `zb_net::NetworkPathEvent`, updating the active `PathProfile` and
    /// pausing bulk transfers briefly during 0-RTT path migrations.
    pub fn on_network_path_event(
        &self,
        event: &NetworkPathEvent,
        est_bw_bps: u64,
        media_bw_bps: u64,
    ) {
        let now_us = self.now_us();
        self.rate_controller.update_path_profile(
            event.active_profile,
            est_bw_bps,
            media_bw_bps,
            now_us,
        );
        if event.is_zero_rtt_migration {
            self.rate_controller
                .pause_until(now_us.saturating_add(WAN_CONTENTION_PAUSE_US));
        }
    }

    pub fn pause_bulk_for(&self, duration: Duration) {
        let until = self
            .now_us()
            .saturating_add(u64::try_from(duration.as_micros()).unwrap_or(u64::MAX));
        self.rate_controller.pause_until(until);
    }

    pub fn set_bulk_paused(&self, paused: bool) {
        self.rate_controller.set_manual_paused(paused);
    }

    /// Registers a peer-provided `.zbbitmap` for `transfer_id` so `send_file` skips completed chunks.
    pub fn set_resume_bitmap(&self, bitmap: TransferBitmap) {
        let mut st = self.lock_state();
        st.sender_resume_bitmaps.insert(bitmap.transfer_id, bitmap);
    }

    /// Cancels an active or future transfer, closing file handles and cleaning up `.zbpart`/`.zbbitmap`.
    pub fn cancel_transfer(&self, transfer_id: u64) {
        let removed = {
            let mut st = self.lock_state();
            st.cancelled_transfers.insert(transfer_id);
            st.active_receives.remove(&transfer_id)
        };
        if let Some(active) = removed {
            let mut rx = lock_active(&active);
            rx.close_and_cleanup_staging();
        }
    }

    pub fn sent_chunks_for(&self, transfer_id: u64) -> u32 {
        self.lock_state()
            .sent_chunks_by_transfer
            .get(&transfer_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn completed_destination(&self, transfer_id: u64) -> Option<PathBuf> {
        self.lock_state()
            .completed_receives
            .get(&transfer_id)
            .map(|c| c.final_path.clone())
    }

    pub fn current_receive_sack(&self, transfer_id: u64) -> Option<(u32, u64)> {
        let active = self.lock_state().active_receives.get(&transfer_id).cloned()?;
        let rx = lock_active(&active);
        Some(rx.window_rx.current_sack())
    }

    /// Verifies that `transfer_id` completed cleanly with matching whole-file `expected_blake3`.
    /// If all chunks are present in an active session not yet finalized, finalizes it on disk first.
    pub fn verify_completed(
        &self,
        transfer_id: u64,
        expected_blake3: [u8; 32],
    ) -> Result<PathBuf, TransferError> {
        let active_opt = {
            let st = self.lock_state();
            if st.cancelled_transfers.contains(&transfer_id) {
                return Err(TransferError::Cancelled);
            }
            if let Some(completed) = st.completed_receives.get(&transfer_id) {
                if completed.file_blake3 != expected_blake3 {
                    return Err(TransferError::HashMismatch { chunk_idx: 0 });
                }
                if !completed.final_path.exists() {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::NotFound,
                        "completed destination file missing on disk",
                    )));
                }
                return Ok(completed.final_path.clone());
            }
            st.active_receives.get(&transfer_id).cloned()
        };

        let Some(active) = active_opt else {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::NotFound,
                format!("transfer {transfer_id} not completed or unknown"),
            )));
        };

        let finalized = {
            let mut rx = lock_active(&active);
            if rx.cancelled {
                return Err(TransferError::Cancelled);
            }
            if !rx.bitmap.is_complete() {
                return Err(TransferError::Io(IoError::new(
                    ErrorKind::UnexpectedEof,
                    format!(
                        "transfer {transfer_id} incomplete ({}/{})",
                        rx.bitmap.completed_chunks(),
                        rx.bitmap.total_chunks
                    ),
                )));
            }
            rx.finalize_to_disk(&self.dest_root, 0)?
        };

        let mut st = self.lock_state();
        st.active_receives.remove(&transfer_id);
        if finalized.file_blake3 != expected_blake3 {
            return Err(TransferError::HashMismatch { chunk_idx: 0 });
        }
        let path = finalized.final_path.clone();
        st.completed_receives.insert(transfer_id, finalized);
        Ok(path)
    }

    /// Initializes (or resumes from `.zbbitmap` + `.zbpart`) an inbound file transfer.
    ///
    /// - For 0-byte empty files (`total_bytes == 0`, `total_chunks == 0`), validates the empty
    ///   BLAKE3 digest and atomically creates the final destination file immediately.
    /// - If a recovered `.zbbitmap` already indicates 100% completion (power loss right before
    ///   atomic rename), immediately verifies whole-file BLAKE3 and promotes `.zbpart` -> `final_path`
    ///   (or deletes corrupted staging files and starts fresh if verification fails).
    pub fn begin_receive(
        &self,
        meta: FileTransferMeta,
    ) -> Result<ReceiveSessionInit, TransferError> {
        {
            let st = self.lock_state();
            if st.cancelled_transfers.contains(&meta.transfer_id) {
                return Err(TransferError::Cancelled);
            }
        }

        let clean_rel = sanitize_relative_path(&meta.sanitized_rel_path)?;
        validate_chunk_count_bound(meta.total_chunks)?;
        let expected_chunks = compute_total_chunks(meta.total_bytes)?;
        if meta.total_chunks != expected_chunks {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidInput,
                "FileTransferMeta total_chunks does not match total_bytes",
            )));
        }

        let final_path = resolve_safe_destination(&self.dest_root, &clean_rel)?;
        if let Some(parent) = final_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Re-verify safe destination after ensuring parent directories exist.
        let final_path = resolve_safe_destination(&self.dest_root, &clean_rel)?;
        let (part_path, bitmap_path) = staging_paths(&final_path, meta.transfer_id)?;
        reject_if_symlink(&part_path)?;
        reject_if_symlink(&bitmap_path)?;

        // Special-case 0-byte empty files: verify empty digest, create empty .zbpart, atomic rename.
        if meta.total_bytes == 0 {
            let empty_hash = *blake3::hash(&[]).as_bytes();
            if meta.file_blake3 != empty_hash {
                return Err(TransferError::HashMismatch { chunk_idx: 0 });
            }
            {
                let mut opts = OpenOptions::new();
                opts.write(true).create(true).truncate(true);
                let file = open_no_follow(&part_path, &mut opts)?;
                file.sync_all()?;
            }
            reject_if_symlink(&part_path)?;
            std::fs::rename(&part_path, &final_path)?;
            let _ = std::fs::remove_file(&bitmap_path);

            let bitmap = TransferBitmap::new(&meta)?;
            let mut st = self.lock_state();
            st.completed_receives.insert(
                meta.transfer_id,
                CompletedTransfer {
                    final_path: final_path.clone(),
                    file_blake3: empty_hash,
                },
            );
            return Ok(ReceiveSessionInit {
                final_path,
                bitmap,
                resumed_from_disk: false,
                already_completed: true,
            });
        }

        // Check for valid resumable `.zbbitmap` + `.zbpart` pair on disk.
        let mut resumed_from_disk = false;
        let loaded_candidate = match TransferBitmap::load(&bitmap_path) {
            Ok(loaded)
                if loaded.matches_meta(&meta)
                    && std::fs::symlink_metadata(&part_path)
                        .map(|m| !m.file_type().is_symlink() && m.len() == meta.total_bytes)
                        .unwrap_or(false) =>
            {
                Some(loaded)
            }
            Err(TransferError::PathTraversalBlocked(msg)) => {
                return Err(TransferError::PathTraversalBlocked(msg));
            }
            _ => None,
        };

        let bitmap = if let Some(loaded) = loaded_candidate {
            if loaded.is_complete() {
                // Power-loss recovery: all chunks were persisted before atomic rename.
                // Verify whole-file BLAKE3 and promote immediately; if corrupted, purge & restart.
                let verified = compute_file_blake3(&part_path)
                    .ok()
                    .filter(|(len, hash)| *len == meta.total_bytes && *hash == meta.file_blake3);
                if let Some((_, actual_hash)) = verified {
                    let safe_final = resolve_safe_destination(&self.dest_root, &clean_rel)?;
                    if safe_final != final_path {
                        cleanup_staging_files(&part_path, &bitmap_path);
                        return Err(TransferError::PathTraversalBlocked(format!(
                            "destination changed during recovery: expected {}, got {}",
                            final_path.display(),
                            safe_final.display()
                        )));
                    }
                    reject_if_symlink(&part_path)?;
                    std::fs::rename(&part_path, &safe_final)?;
                    let _ = std::fs::remove_file(&bitmap_path);

                    let mut st = self.lock_state();
                    st.completed_receives.insert(
                        meta.transfer_id,
                        CompletedTransfer {
                            final_path: safe_final.clone(),
                            file_blake3: actual_hash,
                        },
                    );
                    return Ok(ReceiveSessionInit {
                        final_path: safe_final,
                        bitmap: loaded,
                        resumed_from_disk: true,
                        already_completed: true,
                    });
                } else {
                    cleanup_staging_files(&part_path, &bitmap_path);
                    init_fresh_staging(&meta, &part_path, &bitmap_path)?
                }
            } else {
                resumed_from_disk = true;
                loaded
            }
        } else {
            init_fresh_staging(&meta, &part_path, &bitmap_path)?
        };

        let mut open_opts = OpenOptions::new();
        open_opts.read(true).write(true);
        let part_file = open_no_follow(&part_path, &mut open_opts)?;
        let window_rx = SlidingWindowReceiver::new(meta.total_chunks, Some(&bitmap))?;

        let transfer = Arc::new(Mutex::new(ActiveReceiveTransfer {
            meta: FileTransferMeta {
                sanitized_rel_path: clean_rel,
                ..meta
            },
            final_path: final_path.clone(),
            part_path,
            bitmap_path,
            part_file: Some(part_file),
            bitmap: bitmap.clone(),
            window_rx,
            chunks_since_sync: 0,
            cancelled: false,
        }));

        let mut st = self.lock_state();
        st.active_receives.insert(meta.transfer_id, transfer);

        Ok(ReceiveSessionInit {
            final_path,
            bitmap,
            resumed_from_disk,
            already_completed: false,
        })
    }

    async fn pace_bulk_bytes(&self, transfer_id: u64, bytes: usize) -> Result<(), TransferError> {
        loop {
            if self.lock_state().cancelled_transfers.contains(&transfer_id) {
                return Err(TransferError::Cancelled);
            }
            let now_us = self.now_us();
            match self.rate_controller.try_consume(bytes, now_us) {
                Ok(()) => return Ok(()),
                Err(wait_us) => {
                    let sleep_us = if wait_us == u64::MAX {
                        5_000
                    } else {
                        wait_us.clamp(50, 20_000)
                    };
                    tokio::time::sleep(Duration::from_micros(sleep_us)).await;
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl FileTransferEngine for DefaultFileTransferEngine {
    fn update_path_profile(&self, profile: PathProfile, est_bw_bps: u64, media_bw_bps: u64) {
        self.rate_controller
            .update_path_profile(profile, est_bw_bps, media_bw_bps, self.now_us());
    }

    async fn send_file(
        &self,
        meta: FileTransferMeta,
        source_path: &Path,
    ) -> Result<(), TransferError> {
        {
            let st = self.lock_state();
            if st.cancelled_transfers.contains(&meta.transfer_id) {
                return Err(TransferError::Cancelled);
            }
        }

        let clean_rel = sanitize_relative_path(&meta.sanitized_rel_path)?;
        validate_chunk_count_bound(meta.total_chunks)?;
        let validated_meta = FileTransferMeta {
            sanitized_rel_path: clean_rel,
            ..meta
        };

        let expected_chunks = compute_total_chunks(validated_meta.total_bytes)?;
        if validated_meta.total_chunks != expected_chunks {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidInput,
                "meta.total_chunks does not match meta.total_bytes",
            )));
        }

        // Open and (for non-empty files) mmap on a blocking worker so T4 async threads never stall.
        let owned_source = source_path.to_path_buf();
        let expected_bytes = validated_meta.total_bytes;
        let mmap_opt = tokio::task::spawn_blocking(move || -> Result<Option<Arc<Mmap>>, TransferError> {
            let file = File::open(&owned_source)?;
            let actual_len = file.metadata()?.len();
            if actual_len != expected_bytes {
                return Err(TransferError::Io(IoError::new(
                    ErrorKind::InvalidInput,
                    "source file length does not match meta.total_bytes",
                )));
            }
            if expected_bytes == 0 {
                // Zero-byte empty file: NEVER call `Mmap::map` on a 0-byte file!
                return Ok(None);
            }
            // SAFETY: `file` is opened read-only and verified non-empty (`actual_len == expected_bytes > 0`)
            // before calling `Mmap::map`. The mapping is strictly read-only for the duration of this
            // transfer and every chunk + full-file digest is verified by BLAKE3.
            let mmap = unsafe { Mmap::map(&file)? };
            Ok(Some(Arc::new(mmap)))
        })
        .await
        .map_err(|err| TransferError::Io(IoError::other(format!("blocking mmap task failed: {err}"))))??;

        // Negotiate offer and obtain optional peer resume bitmap.
        let peer_resume = if let Some(sink) = &self.sink {
            sink.on_offer(&validated_meta).await?
        } else {
            None
        };

        // Zero-byte empty file completes immediately after offer verification.
        let Some(mmap) = mmap_opt else {
            let empty_hash = *blake3::hash(&[]).as_bytes();
            if validated_meta.file_blake3 != empty_hash {
                return Err(TransferError::HashMismatch { chunk_idx: 0 });
            }
            self.lock_state()
                .sent_chunks_by_transfer
                .insert(validated_meta.transfer_id, 0);
            if let Some(sink) = &self.sink {
                sink.on_complete(validated_meta.transfer_id, validated_meta.file_blake3)
                    .await?;
            }
            return Ok(());
        };

        let local_resume = self
            .lock_state()
            .sender_resume_bitmaps
            .remove(&validated_meta.transfer_id);
        let active_resume = peer_resume
            .filter(|b| b.matches_meta(&validated_meta))
            .or_else(|| local_resume.filter(|b| b.matches_meta(&validated_meta)));

        let mut window = SlidingWindowSender::new(
            validated_meta.total_chunks,
            DEFAULT_SLIDING_WINDOW_CHUNKS,
            DEFAULT_ARQ_RTO,
            active_resume.as_ref(),
        )?;

        let mut sent_chunks = 0u32;
        while !window.is_complete() {
            if self
                .lock_state()
                .cancelled_transfers
                .contains(&validated_meta.transfer_id)
            {
                window.cancel();
                return Err(TransferError::Cancelled);
            }

            let Some(chunk_idx) = window.next_chunk_to_send(Instant::now())? else {
                break;
            };

            let expected_len = expected_chunk_len(
                validated_meta.total_bytes,
                validated_meta.total_chunks,
                chunk_idx,
            )
            .ok_or(TransferError::HashMismatch { chunk_idx })? as usize;

            let mmap_clone = Arc::clone(&mmap);
            let transfer_id = validated_meta.transfer_id;
            let (chunk_meta, chunk_bytes) = tokio::task::spawn_blocking(
                move || -> Result<(FileChunkMeta, Vec<u8>), TransferError> {
                    let start = (chunk_idx as usize).saturating_mul(TRANSFER_CHUNK_SIZE);
                    let end = start.saturating_add(expected_len);
                    let slice = mmap_clone
                        .get(start..end)
                        .ok_or(TransferError::HashMismatch { chunk_idx })?;
                    let chunk_blake3 = *blake3::hash(slice).as_bytes();
                    Ok((
                        FileChunkMeta {
                            transfer_id,
                            chunk_idx,
                            chunk_len: expected_len as u32,
                            chunk_blake3,
                        },
                        slice.to_vec(),
                    ))
                },
            )
            .await
            .map_err(|err| {
                TransferError::Io(IoError::other(format!("blocking chunk read task failed: {err}")))
            })??;

            self.pace_bulk_bytes(validated_meta.transfer_id, expected_len)
                .await?;

            if let Some(sink) = &self.sink {
                sink.send_chunk(chunk_meta, &chunk_bytes).await?;
            }
            sent_chunks = sent_chunks.saturating_add(1);
            window.on_sack(chunk_idx.saturating_add(1), 0)?;
        }

        self.lock_state()
            .sent_chunks_by_transfer
            .insert(validated_meta.transfer_id, sent_chunks);

        if let Some(sink) = &self.sink {
            sink.on_complete(validated_meta.transfer_id, validated_meta.file_blake3)
                .await?;
        }

        Ok(())
    }

    async fn receive_chunk(&self, chunk: FileChunkMeta, data: &[u8]) -> Result<(), TransferError> {
        // Acquire global state lock only long enough to fetch the per-transfer handle.
        let active = {
            let st = self.lock_state();
            if st.cancelled_transfers.contains(&chunk.transfer_id) {
                return Err(TransferError::Cancelled);
            }
            st.active_receives
                .get(&chunk.transfer_id)
                .cloned()
                .ok_or_else(|| {
                    TransferError::Io(IoError::new(
                        ErrorKind::NotFound,
                        format!("unknown active transfer_id {}", chunk.transfer_id),
                    ))
                })?
        };

        let owned_data = data.to_vec();
        let dest_root = self.dest_root.clone();

        // Execute blocking disk write, bitmap persistence, whole-file BLAKE3, and atomic rename
        // on Tokio's blocking pool so T4 async workers are never stalled.
        let blocking_res = tokio::task::spawn_blocking(move || -> Result<ReceiveChunkOutcome, TransferError> {
            let mut transfer = lock_active(&active);
            if transfer.cancelled {
                return Err(TransferError::Cancelled);
            }

            // Strict bounds, length, and BLAKE3 integrity verification before writing any bytes.
            let expected_len = expected_chunk_len(
                transfer.meta.total_bytes,
                transfer.meta.total_chunks,
                chunk.chunk_idx,
            )
            .ok_or(TransferError::HashMismatch {
                chunk_idx: chunk.chunk_idx,
            })?;

            if chunk.chunk_len != expected_len || owned_data.len() != chunk.chunk_len as usize {
                return Err(TransferError::HashMismatch {
                    chunk_idx: chunk.chunk_idx,
                });
            }

            let computed_hash = *blake3::hash(&owned_data).as_bytes();
            if computed_hash != chunk.chunk_blake3 {
                return Err(TransferError::HashMismatch {
                    chunk_idx: chunk.chunk_idx,
                });
            }

            // Duplicate verified chunk: idempotent no-op.
            if transfer.bitmap.is_set(chunk.chunk_idx) {
                return Ok(ReceiveChunkOutcome::InProgress);
            }

            let offset = (chunk.chunk_idx as u64).saturating_mul(TRANSFER_CHUNK_SIZE as u64);
            let part_file = transfer.part_file.as_mut().ok_or(TransferError::Cancelled)?;
            part_file.seek(SeekFrom::Start(offset))?;
            part_file.write_all(&owned_data)?;

            transfer.bitmap.set(chunk.chunk_idx);
            let _ = transfer.window_rx.on_chunk_received(chunk.chunk_idx)?;
            transfer.chunks_since_sync = transfer.chunks_since_sync.saturating_add(1);

            let is_complete = transfer.bitmap.is_complete();
            let should_sync = is_complete || transfer.chunks_since_sync >= BITMAP_SYNC_INTERVAL_CHUNKS;
            if should_sync {
                transfer.chunks_since_sync = 0;
            }
            transfer
                .bitmap
                .save_atomic_with_sync(&transfer.bitmap_path, should_sync)?;

            if !is_complete {
                return Ok(ReceiveChunkOutcome::InProgress);
            }

            let completed = transfer.finalize_to_disk(&dest_root, chunk.chunk_idx)?;
            Ok(ReceiveChunkOutcome::Completed(completed))
        })
        .await
        .map_err(|err| TransferError::Io(IoError::other(format!("blocking receive task failed: {err}"))))?;

        match blocking_res {
            Ok(ReceiveChunkOutcome::InProgress) => Ok(()),
            Ok(ReceiveChunkOutcome::Completed(completed)) => {
                let mut st = self.lock_state();
                st.active_receives.remove(&chunk.transfer_id);
                st.completed_receives.insert(chunk.transfer_id, completed);
                Ok(())
            }
            Err(err) => {
                // If finalization failed (whole-file hash mismatch or TOCTOU) and marked transfer
                // cancelled/cleaned up, remove it from `active_receives`.
                let mut st = self.lock_state();
                if let Some(entry) = st.active_receives.get(&chunk.transfer_id) {
                    if lock_active(entry).cancelled {
                        st.active_receives.remove(&chunk.transfer_id);
                    }
                }
                Err(err)
            }
        }
    }
}

/// Direct peer sink bridging a sender `DefaultFileTransferEngine` to a receiver
/// `DefaultFileTransferEngine` via `FileWireFrame` binary encoding/decoding.
pub struct PeerFileTransferSink {
    receiver: Arc<DefaultFileTransferEngine>,
}

impl PeerFileTransferSink {
    pub fn new(receiver: Arc<DefaultFileTransferEngine>) -> Self {
        Self { receiver }
    }
}

#[async_trait::async_trait]
impl FileChunkSink for PeerFileTransferSink {
    async fn on_offer(
        &self,
        meta: &FileTransferMeta,
    ) -> Result<Option<TransferBitmap>, TransferError> {
        let encoded = FileWireFrame::TransferOffer(meta.clone()).encode()?;
        let decoded_meta = match FileWireFrame::decode(&encoded)? {
            FileWireFrame::TransferOffer(m) => m,
            _ => {
                return Err(TransferError::Io(IoError::new(
                    ErrorKind::InvalidData,
                    "unexpected wire frame",
                )));
            }
        };
        let init = self.receiver.begin_receive(decoded_meta)?;
        if init.resumed_from_disk || init.already_completed {
            Ok(Some(init.bitmap))
        } else {
            Ok(None)
        }
    }

    async fn send_chunk(&self, chunk: FileChunkMeta, data: &[u8]) -> Result<(), TransferError> {
        let encoded = FileWireFrame::ChunkData {
            meta: chunk,
            data: data.to_vec(),
        }
        .encode()?;
        match FileWireFrame::decode(&encoded)? {
            FileWireFrame::ChunkData { meta, data } => {
                self.receiver.receive_chunk(meta, &data).await
            }
            _ => Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "unexpected wire frame",
            ))),
        }
    }

    async fn on_complete(
        &self,
        transfer_id: u64,
        file_blake3: [u8; 32],
    ) -> Result<(), TransferError> {
        let encoded = FileWireFrame::TransferComplete {
            transfer_id,
            file_blake3,
        }
        .encode()?;
        match FileWireFrame::decode(&encoded)? {
            FileWireFrame::TransferComplete {
                transfer_id: decoded_id,
                file_blake3: decoded_hash,
            } => {
                let _ = self.receiver.verify_completed(decoded_id, decoded_hash)?;
                Ok(())
            }
            _ => Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "unexpected wire frame",
            ))),
        }
    }
}

fn lock_active(
    active: &Mutex<ActiveReceiveTransfer>,
) -> std::sync::MutexGuard<'_, ActiveReceiveTransfer> {
    match active.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn cleanup_staging_files(part_path: &Path, bitmap_path: &Path) {
    let _ = std::fs::remove_file(part_path);
    let _ = std::fs::remove_file(bitmap_path);
    if let Some(name) = bitmap_path.file_name().and_then(|n| n.to_str()) {
        let tmp_bitmap = bitmap_path.with_file_name(format!("{name}.tmp"));
        let _ = std::fs::remove_file(tmp_bitmap);
    }
}

fn init_fresh_staging(
    meta: &FileTransferMeta,
    part_path: &Path,
    bitmap_path: &Path,
) -> Result<TransferBitmap, TransferError> {
    let fresh = TransferBitmap::new(meta)?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(true);
    let file = open_no_follow(part_path, &mut opts)?;
    file.set_len(meta.total_bytes)?;
    file.sync_data()?;
    fresh.save_atomic(bitmap_path)?;
    Ok(fresh)
}

/// Truncates `s` to at most `max_bytes` along a valid UTF-8 character boundary.
fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Computes sibling `.zbpart` and `.zbbitmap` paths strictly within `<= 255` filename bytes
/// (including the `.tmp` suffix used during atomic bitmap persistence).
pub fn staging_paths(
    final_path: &Path,
    transfer_id: u64,
) -> Result<(PathBuf, PathBuf), TransferError> {
    let base_name = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            TransferError::PathTraversalBlocked("destination path missing filename".to_string())
        })?;

    let prefix = if base_name.len() <= STAGING_DIRECT_PREFIX_MAX {
        base_name.to_string()
    } else {
        let truncated = truncate_utf8_prefix(base_name, STAGING_HASHED_PREFIX_MAX);
        let digest = blake3::hash(base_name.as_bytes());
        let h = digest.as_bytes();
        let short_hash = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
        format!("{truncated}_{short_hash:08x}")
    };

    let part_path = final_path.with_file_name(format!("{prefix}.{transfer_id:016x}.zbpart"));
    let bitmap_path = final_path.with_file_name(format!("{prefix}.{transfer_id:016x}.zbbitmap"));
    Ok((part_path, bitmap_path))
}

fn read_u16_le(data: &[u8], offset: usize) -> Result<u16, TransferError> {
    let slice = data.get(offset..offset + 2).ok_or_else(|| {
        TransferError::Io(IoError::new(
            ErrorKind::UnexpectedEof,
            "unexpected EOF reading u16",
        ))
    })?;
    let mut arr = [0u8; 2];
    arr.copy_from_slice(slice);
    Ok(u16::from_le_bytes(arr))
}

fn read_u32_le(data: &[u8], offset: usize) -> Result<u32, TransferError> {
    let slice = data.get(offset..offset + 4).ok_or_else(|| {
        TransferError::Io(IoError::new(
            ErrorKind::UnexpectedEof,
            "unexpected EOF reading u32",
        ))
    })?;
    let mut arr = [0u8; 4];
    arr.copy_from_slice(slice);
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(data: &[u8], offset: usize) -> Result<u64, TransferError> {
    let slice = data.get(offset..offset + 8).ok_or_else(|| {
        TransferError::Io(IoError::new(
            ErrorKind::UnexpectedEof,
            "unexpected EOF reading u64",
        ))
    })?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(slice);
    Ok(u64::from_le_bytes(arr))
}
