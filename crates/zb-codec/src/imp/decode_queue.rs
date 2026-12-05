//! Lock-free, wait-free, zero-allocation `LatestFrameQueue<T>` enforcing
//! `MAX_DECODE_TO_PRESENT_QUEUE_DEPTH = 1` ("Never Accumulate > 1 Frame").
//!
//! Internally uses a 3-slot inline triple-buffer mailbox (`[UnsafeCell<MaybeUninit<T>>; 3]`):
//! - At any instant, at most `1` decoded frame is queued in the shared slot.
//! - Pushing a newer frame while 1 frame is already queued atomically swaps the
//!   shared slot and immediately drops the stale frame on the producer side,
//!   incrementing `dropped_stale_frames` with zero mutexes and zero heap allocation.
//! - Supports both direct single-handle usage (`&mut self`) and cross-thread SPSC
//!   splitting via [`LatestFrameQueue::split`].

use crate::contract::MAX_DECODE_TO_PRESENT_QUEUE_DEPTH;
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::Arc;

const SLOT_INDEX_MASK: u8 = 0b011;
const HAS_FRAME_BIT: u8 = 0b100;

/// Snapshot of [`LatestFrameQueue`] statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeQueueStats {
    pub pushed_frames: u64,
    pub popped_frames: u64,
    pub dropped_stale_frames: u64,
    pub current_depth: usize,
}

#[repr(align(64))]
struct CachePadded<T>(T);

/// Wait-free SPSC 3-slot mailbox backing [`LatestFrameQueue`].
///
/// Ownership invariant across all 3 slots (`0`, `1`, `2`):
/// At every point outside an atomic `swap` on `shared_state`, the triple
/// `{producer_slot, shared_state & SLOT_INDEX_MASK, consumer_slot}` is an exact
/// permutation of `{0, 1, 2}`:
/// - `slots[producer_slot]` is ALWAYS uninitialized outside `push`.
/// - `slots[consumer_slot]` is ALWAYS uninitialized outside `pop`.
/// - `slots[shared_state & SLOT_INDEX_MASK]` is initialized iff
///   `(shared_state & HAS_FRAME_BIT) != 0`.
struct LatestFrameMailbox<T> {
    slots: [UnsafeCell<MaybeUninit<T>>; 3],
    /// Bit 2 (`HAS_FRAME_BIT`): 1 if a frame is waiting in the shared slot.
    /// Bits 0..=1 (`SLOT_INDEX_MASK`): slot index `0`, `1`, or `2`.
    shared_state: CachePadded<AtomicU8>,
    producer_slot: CachePadded<AtomicU8>,
    consumer_slot: CachePadded<AtomicU8>,
    pushed_frames: CachePadded<AtomicU64>,
    popped_frames: CachePadded<AtomicU64>,
    dropped_stale_frames: CachePadded<AtomicU64>,
}

// SAFETY: Access to `slots[i]` is strictly partitioned by the atomic permutation
// protocol on `shared_state` with Acquire/Release synchronization. `LatestFrameProducer`
// and `LatestFrameConsumer` take `&mut self` and are `!Clone`, enforcing SPSC statically.
unsafe impl<T: Send> Send for LatestFrameMailbox<T> {}
// SAFETY: Single producer and single consumer never access the same slot concurrently;
// ownership handoff happens exclusively through `shared_state.swap(..., Ordering::AcqRel)`.
unsafe impl<T: Send> Sync for LatestFrameMailbox<T> {}

impl<T> LatestFrameMailbox<T> {
    const fn new() -> Self {
        Self {
            slots: [
                UnsafeCell::new(MaybeUninit::uninit()),
                UnsafeCell::new(MaybeUninit::uninit()),
                UnsafeCell::new(MaybeUninit::uninit()),
            ],
            // Producer owns slot 0 (empty), shared owns slot 1 (empty), consumer owns slot 2 (empty).
            shared_state: CachePadded(AtomicU8::new(1)),
            producer_slot: CachePadded(AtomicU8::new(0)),
            consumer_slot: CachePadded(AtomicU8::new(2)),
            pushed_frames: CachePadded(AtomicU64::new(0)),
            popped_frames: CachePadded(AtomicU64::new(0)),
            dropped_stale_frames: CachePadded(AtomicU64::new(0)),
        }
    }

    /// # Safety
    /// Must only be invoked by the single exclusive producer (no concurrent `push_raw`).
    unsafe fn push_raw(&self, frame: T) -> bool {
        let p = self.producer_slot.0.load(Ordering::Relaxed) as usize;
        // SAFETY: By the SPSC permutation invariant, `p` is exclusively owned by
        // the producer and currently uninitialized; any prior consumer read of `p`
        // happened-before the consumer's `Release` swap that returned `p` to `shared_state`,
        // which synchronized with the `Acquire` swap that gave `p` to the producer.
        unsafe {
            (*self.slots[p].get()).write(frame);
        }

        let next_shared = HAS_FRAME_BIT | (p as u8);
        let prev = self.shared_state.0.swap(next_shared, Ordering::AcqRel);
        let prev_idx = (prev & SLOT_INDEX_MASK) as usize;
        let had_stale = (prev & HAS_FRAME_BIT) != 0;

        self.producer_slot.0.store(prev_idx as u8, Ordering::Relaxed);
        self.pushed_frames.0.fetch_add(1, Ordering::Relaxed);

        if had_stale {
            // SAFETY: `prev_idx` was just swapped out of `shared_state` with `HAS_FRAME_BIT`
            // set and `Acquire` ordering, transferring exclusive ownership of its initialized
            // stale `T` back to the producer. Dropping it leaves `slots[prev_idx]` uninitialized,
            // restoring the producer slot invariant.
            unsafe {
                (*self.slots[prev_idx].get()).assume_init_drop();
            }
            self.dropped_stale_frames.0.fetch_add(1, Ordering::Relaxed);
        }

        had_stale
    }

    /// # Safety
    /// Must only be invoked by the single exclusive consumer (no concurrent `pop_raw`).
    unsafe fn pop_raw(&self) -> Option<T> {
        if (self.shared_state.0.load(Ordering::Acquire) & HAS_FRAME_BIT) == 0 {
            return None;
        }

        let c = self.consumer_slot.0.load(Ordering::Relaxed);
        // Swap our empty consumer slot into `shared_state` with `HAS_FRAME_BIT = 0`.
        // Because only the consumer ever clears `HAS_FRAME_BIT`, `prev` is guaranteed
        // to still have `HAS_FRAME_BIT == 1` (possibly pointing to an even newer frame
        // pushed concurrently by the producer).
        let prev = self.shared_state.0.swap(c, Ordering::AcqRel);
        let prev_idx = (prev & SLOT_INDEX_MASK) as usize;
        debug_assert_ne!(prev & HAS_FRAME_BIT, 0);

        self.consumer_slot.0.store(prev_idx as u8, Ordering::Relaxed);

        // SAFETY: `prev_idx` was swapped out of `shared_state` with `HAS_FRAME_BIT` set
        // and `Acquire` ordering, synchronizing with the producer's `Release` swap after
        // initializing `slots[prev_idx]`. `assume_init_read` moves `T` out, leaving
        // `slots[prev_idx]` uninitialized until the next `pop_raw` publishes it with `Release`.
        let frame = unsafe { (*self.slots[prev_idx].get()).assume_init_read() };
        self.popped_frames.0.fetch_add(1, Ordering::Relaxed);
        Some(frame)
    }

    #[inline]
    fn len(&self) -> usize {
        usize::from((self.shared_state.0.load(Ordering::Acquire) & HAS_FRAME_BIT) != 0)
    }

    #[inline]
    fn stats(&self) -> DecodeQueueStats {
        DecodeQueueStats {
            pushed_frames: self.pushed_frames.0.load(Ordering::Relaxed),
            popped_frames: self.popped_frames.0.load(Ordering::Relaxed),
            dropped_stale_frames: self.dropped_stale_frames.0.load(Ordering::Relaxed),
            current_depth: self.len(),
        }
    }
}

impl<T> Drop for LatestFrameMailbox<T> {
    fn drop(&mut self) {
        let state = *self.shared_state.0.get_mut();
        if (state & HAS_FRAME_BIT) != 0 {
            let idx = (state & SLOT_INDEX_MASK) as usize;
            // SAFETY: `&mut self` guarantees exclusive access on drop; `HAS_FRAME_BIT`
            // proves `slots[idx]` holds an initialized `T` that has not been popped.
            unsafe {
                (*self.slots[idx].get()).assume_init_drop();
            }
        }
    }
}

/// Zero-allocation latest-frame-wins queue enforcing `MAX_DECODE_TO_PRESENT_QUEUE_DEPTH = 1`.
///
/// Guarantees that pushing a newer decoded frame when 1 frame is already queued
/// drops the stale frame immediately so decode-to-present latency never accumulates.
pub struct LatestFrameQueue<T> {
    inner: LatestFrameMailbox<T>,
}

impl<T> Default for LatestFrameQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestFrameQueue<T> {
    pub const fn new() -> Self {
        Self {
            inner: LatestFrameMailbox::new(),
        }
    }

    pub const fn capacity(&self) -> usize {
        MAX_DECODE_TO_PRESENT_QUEUE_DEPTH
    }

    /// Pushes `frame` into the 1-slot queue with zero heap allocation.
    ///
    /// Returns `true` if a stale unconsumed frame was immediately dropped.
    pub fn push(&mut self, frame: T) -> bool {
        // SAFETY: `&mut self` guarantees exclusive producer access with no concurrent push.
        unsafe { self.inner.push_raw(frame) }
    }

    /// Pops the latest queued frame with zero heap allocation, or returns `None` if empty.
    pub fn pop(&mut self) -> Option<T> {
        // SAFETY: `&mut self` guarantees exclusive consumer access with no concurrent pop.
        unsafe { self.inner.pop_raw() }
    }

    /// Drops any currently queued frame immediately without returning it.
    pub fn clear(&mut self) -> bool {
        self.pop().is_some()
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn pushed_frames(&self) -> u64 {
        self.inner.pushed_frames.0.load(Ordering::Relaxed)
    }

    pub fn popped_frames(&self) -> u64 {
        self.inner.popped_frames.0.load(Ordering::Relaxed)
    }

    pub fn dropped_stale_frames(&self) -> u64 {
        self.inner.dropped_stale_frames.0.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> DecodeQueueStats {
        self.inner.stats()
    }

    /// Splits this queue into lock-free SPSC `(LatestFrameProducer, LatestFrameConsumer)`
    /// halves for dedicated decode and render threads.
    pub fn split(self) -> (LatestFrameProducer<T>, LatestFrameConsumer<T>) {
        let shared = Arc::new(self.inner);
        (
            LatestFrameProducer {
                inner: Arc::clone(&shared),
            },
            LatestFrameConsumer { inner: shared },
        )
    }
}

/// Exclusive wait-free producer half for cross-thread decode -> render handoff.
pub struct LatestFrameProducer<T> {
    inner: Arc<LatestFrameMailbox<T>>,
}

impl<T> LatestFrameProducer<T> {
    /// Pushes `frame` with zero heap allocation; drops any stale queued frame immediately.
    /// Returns `true` if a stale frame was dropped.
    pub fn push(&mut self, frame: T) -> bool {
        // SAFETY: `LatestFrameProducer` is `!Clone` and takes `&mut self`, so only one
        // producer call can execute at any time.
        unsafe { self.inner.push_raw(frame) }
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped_stale_frames(&self) -> u64 {
        self.inner.dropped_stale_frames.0.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> DecodeQueueStats {
        self.inner.stats()
    }
}

/// Exclusive wait-free consumer half for cross-thread decode -> render handoff.
pub struct LatestFrameConsumer<T> {
    inner: Arc<LatestFrameMailbox<T>>,
}

impl<T> LatestFrameConsumer<T> {
    /// Pops the latest decoded frame with zero heap allocation, or returns `None`.
    pub fn pop(&mut self) -> Option<T> {
        // SAFETY: `LatestFrameConsumer` is `!Clone` and takes `&mut self`, so only one
        // consumer call can execute at any time.
        unsafe { self.inner.pop_raw() }
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped_stale_frames(&self) -> u64 {
        self.inner.dropped_stale_frames.0.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> DecodeQueueStats {
        self.inner.stats()
    }
}
