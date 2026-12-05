use alloc::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU64, AtomicUsize, Ordering};

use crate::contract::{
    ARENA_SLAB_SLOT_BYTES, ARENA_SLAB_SLOT_COUNT, PACKET_HEADROOM_BYTES, PacketSlot, ProtoError,
};

const PAGE_ALIGN_BYTES: usize = 4096;
const EMPTY_IDX: u16 = u16::MAX;
const SLOT_IDX_MASK: u64 = 0xFFFF;
const ABA_TAG_SHIFT: u32 = 16;
const SLOT_FREE: u8 = 0;
const SLOT_IN_USE: u8 = 1;

/// Lock-free, O(1), zero-runtime-allocation slab pool of `4096 x 1536 B` (`6.0 MiB`)
/// cache-line aligned [`PacketSlot`] entries backed by a single page-aligned OS allocation.
pub struct ArenaSlabPool {
    base: NonNull<PacketSlot>,
    layout: Layout,
    /// Packed Treiber stack head: `(aba_tag: u48) << 16 | (head_idx: u16)`.
    head: AtomicU64,
    available: AtomicUsize,
    next: Box<[AtomicU16]>,
    in_use: Box<[AtomicU8]>,
}

// SAFETY: `ArenaSlabPool` owns the backing `[PacketSlot; ARENA_SLAB_SLOT_COUNT]` allocation
// exclusively and coordinates slot ownership via an atomic ABA-tagged Treiber stack and
// per-slot atomic state flags. `PacketSlot` contains only plain byte/integer fields.
unsafe impl Send for ArenaSlabPool {}

// SAFETY: Safe `&self` methods (`acquire`, `release`, `available`, `capacity`, `allocated_bytes`,
// `is_acquired`) only access atomic synchronization state or exclusively popped slots prior to
// publishing `SLOT_IN_USE`. Safe slot data accessors (`slot_ref`, `slot_mut`) require `&mut self`,
// while concurrent shared-pool slot accessors (`slot_ref_shared`, `slot_mut_shared`) are `unsafe`
// and require the caller to enforce slot-level aliasing invariants.
unsafe impl Sync for ArenaSlabPool {}

impl ArenaSlabPool {
    /// Total byte size of the pre-allocated slab arena (`4096 * 1536 = 6.0 MiB`).
    pub const TOTAL_BYTES: usize = ARENA_SLAB_SLOT_COUNT * ARENA_SLAB_SLOT_BYTES;

    /// Allocates and initializes the 6.0 MiB page-aligned slab arena (`4096` slots).
    pub fn new() -> Self {
        const {
            assert!(ARENA_SLAB_SLOT_COUNT > 0);
            assert!(ARENA_SLAB_SLOT_COUNT < EMPTY_IDX as usize);
            assert!(core::mem::size_of::<PacketSlot>() == ARENA_SLAB_SLOT_BYTES);
            assert!(PAGE_ALIGN_BYTES.is_power_of_two());
            assert!(PAGE_ALIGN_BYTES >= core::mem::align_of::<PacketSlot>());
        }

        let layout = Layout::from_size_align(Self::TOTAL_BYTES, PAGE_ALIGN_BYTES)
            .expect("arena slab layout parameters are valid constants");

        // SAFETY: `layout` has non-zero size (`6_291_456` bytes) and power-of-two 4096-byte
        // page alignment. `alloc_zeroed` returns either a valid zeroed pointer or null.
        let raw = unsafe { alloc_zeroed(layout) };
        let Some(base) = NonNull::new(raw.cast::<PacketSlot>()) else {
            handle_alloc_error(layout);
        };

        let mut next_vec = Vec::with_capacity(ARENA_SLAB_SLOT_COUNT);
        let mut in_use_vec = Vec::with_capacity(ARENA_SLAB_SLOT_COUNT);

        for i in 0..ARENA_SLAB_SLOT_COUNT {
            let next_idx = if i + 1 < ARENA_SLAB_SLOT_COUNT {
                (i + 1) as u16
            } else {
                EMPTY_IDX
            };
            next_vec.push(AtomicU16::new(next_idx));
            in_use_vec.push(AtomicU8::new(SLOT_FREE));

            // SAFETY: `base` points to `ARENA_SLAB_SLOT_COUNT` contiguous `PacketSlot`s and
            // we have exclusive access inside `new()` before returning `Self`.
            let slot = unsafe { &mut *base.as_ptr().add(i) };
            slot.payload_offset = PACKET_HEADROOM_BYTES as u16;
            slot.slab_idx = i as u32;
        }

        Self {
            base,
            layout,
            head: AtomicU64::new(0),
            available: AtomicUsize::new(ARENA_SLAB_SLOT_COUNT),
            next: next_vec.into_boxed_slice(),
            in_use: in_use_vec.into_boxed_slice(),
        }
    }

    /// Returns the total number of slots (`4096`).
    #[inline]
    pub const fn capacity(&self) -> usize {
        ARENA_SLAB_SLOT_COUNT
    }

    /// Returns the total backing allocation size in bytes (`6_291_456`).
    #[inline]
    pub const fn allocated_bytes(&self) -> usize {
        Self::TOTAL_BYTES
    }

    /// Returns the approximate number of currently available free slots.
    #[inline]
    pub fn available(&self) -> usize {
        self.available.load(Ordering::Acquire)
    }

    /// Returns `true` if `idx` is in bounds and currently marked acquired.
    #[inline]
    pub fn is_acquired(&self, idx: u32) -> bool {
        let Some(flag) = self.in_use.get(idx as usize) else {
            return false;
        };
        flag.load(Ordering::Acquire) == SLOT_IN_USE
    }

    /// Acquires a free slot index in O(1) with zero heap allocation.
    ///
    /// Returns `None` if all `4096` slots are currently in use.
    pub fn acquire(&self) -> Option<u32> {
        loop {
            let cur = self.head.load(Ordering::Acquire);
            let idx = (cur & SLOT_IDX_MASK) as u16;
            if idx == EMPTY_IDX {
                return None;
            }
            let tag = cur >> ABA_TAG_SHIFT;
            let next_idx = self.next[idx as usize].load(Ordering::Acquire);
            let new_head = (tag.wrapping_add(1) << ABA_TAG_SHIFT) | u64::from(next_idx);

            if self
                .head
                .compare_exchange_weak(cur, new_head, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let idx32 = u32::from(idx);
                debug_assert_eq!(
                    self.in_use[idx as usize].load(Ordering::Acquire),
                    SLOT_FREE,
                    "treiber stack yielded an already in-use slot"
                );

                // SAFETY: `idx < ARENA_SLAB_SLOT_COUNT`. Having popped `idx` exclusively from
                // `self.head` while `in_use[idx] == SLOT_FREE`, no other thread can pop `idx`
                // or obtain a reference via `slot_ref_shared`/`slot_mut_shared`, and safe
                // `slot_ref`/`slot_mut` require `&mut self`.
                let slot = unsafe { &mut *self.base.as_ptr().add(idx as usize) };
                slot.total_wire_len = 0;
                slot.payload_offset = PACKET_HEADROOM_BYTES as u16;
                slot.payload_len = 0;
                slot.slab_idx = idx32;
                slot.flags = 0;

                self.available.fetch_sub(1, Ordering::AcqRel);
                self.in_use[idx as usize].store(SLOT_IN_USE, Ordering::Release);

                return Some(idx32);
            }
        }
    }

    /// Releases a previously acquired slot index back to the pool in O(1) with zero allocation.
    ///
    /// Returns `Err(ProtoError::InvalidSlot(idx))` on out-of-range index or double release.
    pub fn release(&self, idx: u32) -> Result<(), ProtoError> {
        let slot_i = idx as usize;
        if slot_i >= ARENA_SLAB_SLOT_COUNT {
            return Err(ProtoError::InvalidSlot(idx));
        }

        if self.in_use[slot_i]
            .compare_exchange(SLOT_IN_USE, SLOT_FREE, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(ProtoError::InvalidSlot(idx));
        }

        // Increment `available` before pushing `idx` back onto `self.head` so `available`
        // cannot underflow under concurrent `release` + `acquire`.
        self.available.fetch_add(1, Ordering::AcqRel);

        let idx16 = idx as u16;
        loop {
            let cur = self.head.load(Ordering::Acquire);
            let cur_idx = (cur & SLOT_IDX_MASK) as u16;
            let tag = cur >> ABA_TAG_SHIFT;
            self.next[slot_i].store(cur_idx, Ordering::Release);
            let new_head = (tag.wrapping_add(1) << ABA_TAG_SHIFT) | u64::from(idx16);

            if self
                .head
                .compare_exchange_weak(cur, new_head, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(());
            }
        }
    }

    /// Returns a shared reference to slot `idx` under exclusive `&mut self` pool access.
    #[inline]
    pub fn slot_ref(&mut self, idx: u32) -> Result<&PacketSlot, ProtoError> {
        let slot_i = idx as usize;
        if slot_i >= ARENA_SLAB_SLOT_COUNT {
            return Err(ProtoError::InvalidSlot(idx));
        }
        // SAFETY: `slot_i < ARENA_SLAB_SLOT_COUNT`, `base` points to `ARENA_SLAB_SLOT_COUNT`
        // properly aligned, initialized `PacketSlot`s, and `&mut self` prevents concurrent mutation.
        Ok(unsafe { &*self.base.as_ptr().add(slot_i) })
    }

    /// Returns a mutable reference to slot `idx` under exclusive `&mut self` pool access.
    #[inline]
    pub fn slot_mut(&mut self, idx: u32) -> Result<&mut PacketSlot, ProtoError> {
        let slot_i = idx as usize;
        if slot_i >= ARENA_SLAB_SLOT_COUNT {
            return Err(ProtoError::InvalidSlot(idx));
        }
        // SAFETY: `slot_i < ARENA_SLAB_SLOT_COUNT`, `base` points to `ARENA_SLAB_SLOT_COUNT`
        // properly aligned, initialized `PacketSlot`s, and `&mut self` guarantees exclusivity.
        Ok(unsafe { &mut *self.base.as_ptr().add(slot_i) })
    }

    /// Returns a shared reference to an acquired slot from `&self` for lock-free workers.
    ///
    /// # Safety
    /// The caller must ensure `idx` is currently acquired and remains acquired (not released via
    /// [`ArenaSlabPool::release`]) for the entire lifetime of the returned `&PacketSlot`, and that
    /// no concurrent `&mut PacketSlot` to `idx` exists.
    #[inline]
    pub unsafe fn slot_ref_shared(&self, idx: u32) -> Result<&PacketSlot, ProtoError> {
        let slot_i = idx as usize;
        if slot_i >= ARENA_SLAB_SLOT_COUNT {
            return Err(ProtoError::InvalidSlot(idx));
        }
        if self.in_use[slot_i].load(Ordering::Acquire) != SLOT_IN_USE {
            return Err(ProtoError::InvalidSlot(idx));
        }
        // SAFETY: `slot_i < ARENA_SLAB_SLOT_COUNT`, `in_use[slot_i] == SLOT_IN_USE` ensures
        // metadata reset in `acquire()` happened-before this read, and caller guarantees no
        // concurrent mutable borrow or `release(idx)` occurs while `&PacketSlot` is live.
        Ok(unsafe { &*self.base.as_ptr().add(slot_i) })
    }

    /// Returns a mutable reference to an acquired slot from `&self` for lock-free workers.
    ///
    /// # Safety
    /// The caller must currently own `idx` (acquired via [`ArenaSlabPool::acquire`] and not yet
    /// released) and must ensure no other `&PacketSlot` or `&mut PacketSlot` reference to `idx`
    /// exists concurrently for the lifetime of the returned `&mut PacketSlot`.
    #[inline]
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn slot_mut_shared(&self, idx: u32) -> Result<&mut PacketSlot, ProtoError> {
        let slot_i = idx as usize;
        if slot_i >= ARENA_SLAB_SLOT_COUNT {
            return Err(ProtoError::InvalidSlot(idx));
        }
        if self.in_use[slot_i].load(Ordering::Acquire) != SLOT_IN_USE {
            return Err(ProtoError::InvalidSlot(idx));
        }
        // SAFETY: `slot_i < ARENA_SLAB_SLOT_COUNT` and the caller guarantees exclusive access
        // to this acquired slot with no concurrent references.
        Ok(unsafe { &mut *self.base.as_ptr().add(slot_i) })
    }
}

impl Default for ArenaSlabPool {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ArenaSlabPool {
    fn drop(&mut self) {
        // SAFETY: `self.base` was allocated once in `ArenaSlabPool::new` using `alloc_zeroed`
        // with `self.layout` (`4096 * 1536` bytes, 4096B alignment) and is freed exactly once here.
        unsafe {
            dealloc(self.base.as_ptr().cast::<u8>(), self.layout);
        }
    }
}
