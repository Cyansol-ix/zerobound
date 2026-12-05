use crate::contract::{
    DiscreteInputEvent, InputBatchHeader, LAN_INPUT_REDUNDANCY_N, WAN_INPUT_REDUNDANCY_N,
};
use thiserror::Error;
use zb_proto::PathProfile;

/// Fixed wire size of `InputBatchHeader` in bytes.
pub const INPUT_BATCH_HEADER_BYTES: usize = 4;
/// Fixed wire size of `DiscreteInputEvent` in bytes.
pub const DISCRETE_INPUT_EVENT_BYTES: usize = 8;
/// Maximum number of discrete events accepted in a single input batch packet.
pub const MAX_BATCH_EVENTS: usize = 64;
/// Capacity of the client-side pending event staging queue (stack/inline, zero heap).
pub const PACKER_PENDING_CAP: usize = 32;
/// Capacity of the client-side historical event ring buffer (must be >= `WAN_INPUT_REDUNDANCY_N`).
pub const PACKER_HISTORY_CAP: usize = 16;
/// Loss-rate threshold in permille (`> 1.5%`) that escalates LAN redundancy from `N=3` to `N=5`.
pub const HIGH_LOSS_REDUNDANCY_THRESHOLD_PERMILLE: u16 = 15;

/// Discrete input event type tags matching technical spec `03` §2.5.2.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscreteEventKind {
    KeyDown = 1,
    KeyUp = 2,
    MouseBtnDown = 3,
    MouseBtnUp = 4,
    Wheel = 5,
}

impl DiscreteEventKind {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::KeyDown),
            2 => Some(Self::KeyUp),
            3 => Some(Self::MouseBtnDown),
            4 => Some(Self::MouseBtnUp),
            5 => Some(Self::Wheel),
            _ => None,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RedundancyError {
    #[error("output buffer too small: need {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },
    #[error("truncated input batch packet: need {expected} bytes, got {actual}")]
    TruncatedPacket { expected: usize, actual: usize },
    #[error("too many events in input batch: {count} exceeds maximum {max}")]
    TooManyEvents { count: usize, max: usize },
    #[error("pending input event queue is full (capacity {capacity})")]
    PendingQueueFull { capacity: usize },
}

/// Safe little-endian wire encoding for `InputBatchHeader` (no unaligned packed references).
#[inline]
pub fn encode_batch_header(hdr: &InputBatchHeader, out: &mut [u8]) -> Result<(), RedundancyError> {
    if out.len() < INPUT_BATCH_HEADER_BYTES {
        return Err(RedundancyError::BufferTooSmall {
            expected: INPUT_BATCH_HEADER_BYTES,
            actual: out.len(),
        });
    }
    out[0] = hdr.current_count;
    out[1] = hdr.redundant_count;
    out[2] = hdr.mouse_btn_mask;
    out[3] = hdr.reserved;
    Ok(())
}

/// Safe little-endian wire decoding for `InputBatchHeader`.
#[inline]
pub fn decode_batch_header(buf: &[u8]) -> Result<InputBatchHeader, RedundancyError> {
    if buf.len() < INPUT_BATCH_HEADER_BYTES {
        return Err(RedundancyError::TruncatedPacket {
            expected: INPUT_BATCH_HEADER_BYTES,
            actual: buf.len(),
        });
    }
    Ok(InputBatchHeader {
        current_count: buf[0],
        redundant_count: buf[1],
        mouse_btn_mask: buf[2],
        reserved: buf[3],
    })
}

/// Safe little-endian wire encoding for `DiscreteInputEvent` (8 bytes).
#[inline]
pub fn encode_discrete_event(
    ev: &DiscreteInputEvent,
    out: &mut [u8],
) -> Result<(), RedundancyError> {
    if out.len() < DISCRETE_INPUT_EVENT_BYTES {
        return Err(RedundancyError::BufferTooSmall {
            expected: DISCRETE_INPUT_EVENT_BYTES,
            actual: out.len(),
        });
    }
    let seq = ev.event_seq;
    let val = ev.value;
    out[0..4].copy_from_slice(&seq.to_le_bytes());
    out[4] = ev.kind;
    out[5] = ev.code;
    out[6..8].copy_from_slice(&val.to_le_bytes());
    Ok(())
}

/// Safe little-endian wire decoding for `DiscreteInputEvent` (8 bytes).
#[inline]
pub fn decode_discrete_event(buf: &[u8]) -> Result<DiscreteInputEvent, RedundancyError> {
    if buf.len() < DISCRETE_INPUT_EVENT_BYTES {
        return Err(RedundancyError::TruncatedPacket {
            expected: DISCRETE_INPUT_EVENT_BYTES,
            actual: buf.len(),
        });
    }
    let event_seq = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let kind = buf[4];
    let code = buf[5];
    let value = i16::from_le_bytes([buf[6], buf[7]]);
    Ok(DiscreteInputEvent {
        event_seq,
        kind,
        code,
        value,
    })
}

#[inline]
const fn empty_event() -> DiscreteInputEvent {
    DiscreteInputEvent {
        event_seq: 0,
        kind: 0,
        code: 0,
        value: 0,
    }
}

/// RFC 1982 wrap-around aware sequence comparison: returns `true` iff `a` is strictly newer than `b`.
#[inline]
pub const fn seq_is_newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// Client-side zero-heap-allocation adaptive redundancy packer (`N=3` on LAN, `N=5` on WAN/high-loss).
///
/// Maintains a fixed-size inline ring buffer of recently transmitted `DiscreteInputEvent`s
/// and packs `InputBatchHeader` + new events + `N` historical events directly into a
/// caller-provided output slice.
#[derive(Debug, Clone)]
pub struct InputRedundancyPacker {
    next_event_seq: u32,
    base_redundancy_n: u8,
    effective_redundancy_n: u8,
    mouse_btn_mask: u8,
    pending: [DiscreteInputEvent; PACKER_PENDING_CAP],
    pending_len: usize,
    history: [DiscreteInputEvent; PACKER_HISTORY_CAP],
    history_write_idx: usize,
    history_len: usize,
}

impl InputRedundancyPacker {
    /// Creates a new packer configured for the supplied `PathProfile`.
    #[inline]
    pub const fn new(profile: PathProfile) -> Self {
        let base_n = Self::redundancy_for_profile(profile);
        Self {
            next_event_seq: 1,
            base_redundancy_n: base_n,
            effective_redundancy_n: base_n,
            mouse_btn_mask: 0,
            pending: [empty_event(); PACKER_PENDING_CAP],
            pending_len: 0,
            history: [empty_event(); PACKER_HISTORY_CAP],
            history_write_idx: 0,
            history_len: 0,
        }
    }

    #[inline]
    pub const fn redundancy_for_profile(profile: PathProfile) -> u8 {
        match profile {
            PathProfile::Lan { .. } => LAN_INPUT_REDUNDANCY_N,
            PathProfile::WanP2p { .. } => WAN_INPUT_REDUNDANCY_N,
        }
    }

    #[inline]
    pub fn set_path_profile(&mut self, profile: PathProfile) {
        let base_n = Self::redundancy_for_profile(profile);
        self.base_redundancy_n = base_n;
        self.effective_redundancy_n = base_n;
    }

    /// Dynamically escalates redundancy to `WAN_INPUT_REDUNDANCY_N` (`N=5`) whenever
    /// sustained loss exceeds `1.5%` (`> 15` permille), and restores the profile baseline
    /// once loss subsides.
    #[inline]
    pub fn update_loss_rate_permille(&mut self, loss_rate_permille: u16) {
        if loss_rate_permille > HIGH_LOSS_REDUNDANCY_THRESHOLD_PERMILLE {
            self.effective_redundancy_n = WAN_INPUT_REDUNDANCY_N;
        } else {
            self.effective_redundancy_n = self.base_redundancy_n;
        }
    }

    #[inline]
    pub const fn redundancy_n(&self) -> u8 {
        self.effective_redundancy_n
    }

    #[inline]
    pub const fn pending_len(&self) -> usize {
        self.pending_len
    }

    #[inline]
    pub const fn history_len(&self) -> usize {
        self.history_len
    }

    #[inline]
    pub const fn mouse_btn_mask(&self) -> u8 {
        self.mouse_btn_mask
    }

    #[inline]
    pub fn set_mouse_btn_mask(&mut self, mask: u8) {
        self.mouse_btn_mask = mask;
    }

    /// Enqueues a new discrete input event (key press/release, mouse button, or wheel)
    /// and returns its assigned monotonic `event_seq`.
    pub fn push_event(
        &mut self,
        kind: DiscreteEventKind,
        code: u8,
        value: i16,
    ) -> Result<u32, RedundancyError> {
        if self.pending_len >= PACKER_PENDING_CAP {
            return Err(RedundancyError::PendingQueueFull {
                capacity: PACKER_PENDING_CAP,
            });
        }

        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.wrapping_add(1);

        // Keep authoritative mouse_btn_mask snapshot synchronized with mouse button events.
        if code < 8 {
            let bit = 1u8 << code;
            match kind {
                DiscreteEventKind::MouseBtnDown => self.mouse_btn_mask |= bit,
                DiscreteEventKind::MouseBtnUp => self.mouse_btn_mask &= !bit,
                _ => {}
            }
        }

        self.pending[self.pending_len] = DiscreteInputEvent {
            event_seq: seq,
            kind: kind as u8,
            code,
            value,
        };
        self.pending_len += 1;
        Ok(seq)
    }

    /// Computes the exact wire byte length required by the next `pack_batch()` call.
    #[inline]
    pub fn next_batch_wire_len(&self) -> usize {
        let redundant = self.history_len.min(self.effective_redundancy_n as usize);
        INPUT_BATCH_HEADER_BYTES + (self.pending_len + redundant) * DISCRETE_INPUT_EVENT_BYTES
    }

    /// Packs `InputBatchHeader` + pending new events + `N` most recent historical events
    /// directly into `out` with zero heap allocation.
    ///
    /// Wire layout:
    /// `[InputBatchHeader (4B)][new_events (current_count * 8B)][historical_events (redundant_count * 8B)]`
    pub fn pack_batch(&mut self, out: &mut [u8]) -> Result<usize, RedundancyError> {
        let current_count = self.pending_len;
        let redundant_count = self.history_len.min(self.effective_redundancy_n as usize);
        let total_events = current_count + redundant_count;
        if total_events > MAX_BATCH_EVENTS {
            return Err(RedundancyError::TooManyEvents {
                count: total_events,
                max: MAX_BATCH_EVENTS,
            });
        }

        let needed = INPUT_BATCH_HEADER_BYTES + total_events * DISCRETE_INPUT_EVENT_BYTES;
        if out.len() < needed {
            return Err(RedundancyError::BufferTooSmall {
                expected: needed,
                actual: out.len(),
            });
        }

        let header = InputBatchHeader {
            current_count: current_count as u8,
            redundant_count: redundant_count as u8,
            mouse_btn_mask: self.mouse_btn_mask,
            reserved: 0,
        };
        encode_batch_header(&header, &mut out[..INPUT_BATCH_HEADER_BYTES])?;

        let mut offset = INPUT_BATCH_HEADER_BYTES;
        for ev in &self.pending[..current_count] {
            encode_discrete_event(ev, &mut out[offset..offset + DISCRETE_INPUT_EVENT_BYTES])?;
            offset += DISCRETE_INPUT_EVENT_BYTES;
        }

        // Emit the `redundant_count` most recent historical events in chronological order.
        if redundant_count > 0 {
            let start_idx =
                (self.history_write_idx + PACKER_HISTORY_CAP - redundant_count) % PACKER_HISTORY_CAP;
            for i in 0..redundant_count {
                let ring_idx = (start_idx + i) % PACKER_HISTORY_CAP;
                encode_discrete_event(
                    &self.history[ring_idx],
                    &mut out[offset..offset + DISCRETE_INPUT_EVENT_BYTES],
                )?;
                offset += DISCRETE_INPUT_EVENT_BYTES;
            }
        }

        // Advance pending events into the historical ring buffer.
        for &ev in &self.pending[..current_count] {
            self.history[self.history_write_idx] = ev;
            self.history_write_idx = (self.history_write_idx + 1) % PACKER_HISTORY_CAP;
            if self.history_len < PACKER_HISTORY_CAP {
                self.history_len += 1;
            }
        }
        self.pending_len = 0;

        Ok(needed)
    }
}

/// Zero-heap-allocation decoded batch returned by `InputRedundancyReceiver`.
/// Contains only deduplicated, newly-applicable events sorted in ascending `event_seq` order.
#[derive(Debug, Clone)]
pub struct DecodedInputBatch {
    pub header: InputBatchHeader,
    events: [DiscreteInputEvent; MAX_BATCH_EVENTS],
    len: usize,
    recovered_count: usize,
}

impl DecodedInputBatch {
    #[inline]
    pub fn events(&self) -> &[DiscreteInputEvent] {
        &self.events[..self.len]
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub const fn mouse_btn_mask(&self) -> u8 {
        self.header.mouse_btn_mask
    }

    /// Number of events in this batch that were recovered from the redundant tail
    /// (i.e. events that had been skipped due to prior packet loss).
    #[inline]
    pub const fn recovered_count(&self) -> usize {
        self.recovered_count
    }
}

/// Host-side zero-heap-allocation redundancy receiver & deduplicator.
///
/// Tracks `last_applied_event_seq`, discards already-applied or duplicate events,
/// and replays all skipped events immediately in ascending `event_seq` order with 0ms wait.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputRedundancyReceiver {
    last_applied_event_seq: u32,
    last_mouse_btn_mask: u8,
    total_applied_events: u64,
    total_recovered_events: u64,
    total_deduplicated_events: u64,
}

impl InputRedundancyReceiver {
    #[inline]
    pub const fn new() -> Self {
        Self {
            last_applied_event_seq: 0,
            last_mouse_btn_mask: 0,
            total_applied_events: 0,
            total_recovered_events: 0,
            total_deduplicated_events: 0,
        }
    }

    #[inline]
    pub const fn last_applied_event_seq(&self) -> u32 {
        self.last_applied_event_seq
    }

    #[inline]
    pub const fn last_mouse_btn_mask(&self) -> u8 {
        self.last_mouse_btn_mask
    }

    #[inline]
    pub const fn total_applied_events(&self) -> u64 {
        self.total_applied_events
    }

    #[inline]
    pub const fn total_recovered_events(&self) -> u64 {
        self.total_recovered_events
    }

    #[inline]
    pub const fn total_deduplicated_events(&self) -> u64 {
        self.total_deduplicated_events
    }

    /// Decodes an incoming input batch slice, filters out any event with
    /// `event_seq <= last_applied_event_seq`, sorts the remaining novel events in
    /// ascending `event_seq` order, removes intra-batch duplicates, and advances
    /// `last_applied_event_seq` immediately (0ms wait).
    pub fn process_batch(&mut self, packet: &[u8]) -> Result<DecodedInputBatch, RedundancyError> {
        let header = decode_batch_header(packet)?;
        let current_count = header.current_count as usize;
        let redundant_count = header.redundant_count as usize;
        let total = current_count + redundant_count;

        if total > MAX_BATCH_EVENTS {
            return Err(RedundancyError::TooManyEvents {
                count: total,
                max: MAX_BATCH_EVENTS,
            });
        }

        let expected_bytes = INPUT_BATCH_HEADER_BYTES + total * DISCRETE_INPUT_EVENT_BYTES;
        if packet.len() < expected_bytes {
            return Err(RedundancyError::TruncatedPacket {
                expected: expected_bytes,
                actual: packet.len(),
            });
        }

        let mut novel = [empty_event(); MAX_BATCH_EVENTS];
        let mut novel_len = 0usize;
        let mut recovered_count = 0usize;
        let mut matches_latest_seq = false;

        let mut offset = INPUT_BATCH_HEADER_BYTES;
        for idx in 0..total {
            let ev = decode_discrete_event(&packet[offset..offset + DISCRETE_INPUT_EVENT_BYTES])?;
            offset += DISCRETE_INPUT_EVENT_BYTES;

            let seq = ev.event_seq;
            if seq == self.last_applied_event_seq {
                matches_latest_seq = true;
            }
            if !seq_is_newer(seq, self.last_applied_event_seq) {
                self.total_deduplicated_events += 1;
                continue;
            }

            // Guard against intra-packet duplicate event_seq.
            let mut duplicate = false;
            for existing in &novel[..novel_len] {
                if existing.event_seq == seq {
                    duplicate = true;
                    break;
                }
            }
            if duplicate {
                self.total_deduplicated_events += 1;
                continue;
            }

            if idx >= current_count {
                recovered_count += 1;
            }
            novel[novel_len] = ev;
            novel_len += 1;
        }

        // Insertion sort by wrap-around aware ascending `event_seq` (zero allocation, tiny N).
        for i in 1..novel_len {
            let key = novel[i];
            let key_seq = key.event_seq;
            let mut j = i;
            while j > 0 && seq_is_newer(novel[j - 1].event_seq, key_seq) {
                novel[j] = novel[j - 1];
                j -= 1;
            }
            novel[j] = key;
        }

        if novel_len > 0 {
            self.last_applied_event_seq = novel[novel_len - 1].event_seq;
            self.total_applied_events += novel_len as u64;
            self.total_recovered_events += recovered_count as u64;
        }
        // Only update authoritative mouse button mask from fresh packets (containing novel events,
        // empty state-sync batches, or matching the latest applied sequence), preventing delayed
        // out-of-order UDP packets from rolling back `last_mouse_btn_mask`.
        if novel_len > 0 || total == 0 || matches_latest_seq {
            self.last_mouse_btn_mask = header.mouse_btn_mask;
        }

        Ok(DecodedInputBatch {
            header,
            events: novel,
            len: novel_len,
            recovered_count,
        })
    }
}
