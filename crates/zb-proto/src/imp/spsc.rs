#[cfg(feature = "alloc")]
use alloc::sync::Arc;
use core::cell::{Cell, UnsafeCell};
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicUsize, Ordering};

#[repr(align(64))]
struct CacheLinePaddedAtomicUsize {
    value: AtomicUsize,
}

impl CacheLinePaddedAtomicUsize {
    const fn new(v: usize) -> Self {
        Self {
            value: AtomicUsize::new(v),
        }
    }
}

/// Lock-free single-producer single-consumer (SPSC) bounded ring buffer.
///
/// `head` and `tail` are each aligned to 64-byte cache lines to eliminate false sharing,
/// and all atomic synchronization strictly uses `Ordering::Acquire` and `Ordering::Release`.
/// Capacity `N` is verified at compile time to be a power of two (`N >= 2`).
///
/// `SpscRingBuffer` is intentionally `!Sync` so safe Rust cannot concurrently call `try_push`
/// or `try_pop` from multiple threads without first calling [`SpscRingBuffer::split`] or
/// [`SpscRingBuffer::split_owned`].
pub struct SpscRingBuffer<T, const N: usize> {
    head: CacheLinePaddedAtomicUsize,
    tail: CacheLinePaddedAtomicUsize,
    buf: [UnsafeCell<MaybeUninit<T>>; N],
}

// SAFETY: `SpscRingBuffer` transfers ownership of `T` values from producer to consumer;
// `T: Send` is sufficient for moving the buffer across threads.
unsafe impl<T: Send, const N: usize> Send for SpscRingBuffer<T, N> {}

impl<T, const N: usize> SpscRingBuffer<T, N> {
    const VALIDATE_CAPACITY: () = assert!(
        N.is_power_of_two() && N >= 2,
        "SpscRingBuffer capacity N must be a power of two >= 2"
    );
    const MASK: usize = N - 1;

    /// Creates a new empty ring buffer.
    ///
    /// Fails to compile if `N` is not a power of two `>= 2`.
    pub const fn new() -> Self {
        let () = Self::VALIDATE_CAPACITY;
        Self {
            head: CacheLinePaddedAtomicUsize::new(0),
            tail: CacheLinePaddedAtomicUsize::new(0),
            buf: [const { UnsafeCell::new(MaybeUninit::uninit()) }; N],
        }
    }

    /// Returns the fixed compile-time capacity `N`.
    #[inline]
    pub const fn capacity(&self) -> usize {
        let () = Self::VALIDATE_CAPACITY;
        N
    }

    /// Attempts to push `item` into the ring buffer under exclusive `&mut self` access.
    #[inline]
    pub fn try_push(&mut self, item: T) -> Result<(), T> {
        self.try_push_inner(item)
    }

    /// Attempts to pop the oldest item from the ring buffer under exclusive `&mut self` access.
    #[inline]
    pub fn try_pop(&mut self) -> Option<T> {
        self.try_pop_inner()
    }

    /// Internal single-producer push path; caller must guarantee exclusive producer access.
    #[inline]
    fn try_push_inner(&self, item: T) -> Result<(), T> {
        let tail = self.tail.value.load(Ordering::Acquire);
        let head = self.head.value.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= N {
            return Err(item);
        }

        let slot_idx = tail & Self::MASK;
        // SAFETY: `tail.wrapping_sub(head) < N` guarantees `slot_idx` is not currently
        // owned by the consumer, and only a single `!Sync` producer can call `try_push_inner`
        // before `self.tail` is published with `Ordering::Release`.
        unsafe {
            (*self.buf[slot_idx].get()).write(item);
        }
        self.tail.value.store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Internal single-consumer pop path; caller must guarantee exclusive consumer access.
    #[inline]
    fn try_pop_inner(&self) -> Option<T> {
        let head = self.head.value.load(Ordering::Acquire);
        let tail = self.tail.value.load(Ordering::Acquire);
        if tail == head {
            return None;
        }

        let slot_idx = head & Self::MASK;
        // SAFETY: `tail != head` (with `Acquire` load of `self.tail`) synchronizes-with the
        // producer's `Release` store, guaranteeing `buf[slot_idx]` is initialized and won't
        // be overwritten by the producer until `self.head` is published with `Ordering::Release`.
        let item = unsafe { (*self.buf[slot_idx].get()).assume_init_read() };
        self.head.value.store(head.wrapping_add(1), Ordering::Release);
        Some(item)
    }

    /// Returns the number of items currently queued in the ring buffer.
    #[inline]
    pub fn len(&self) -> usize {
        let head = self.head.value.load(Ordering::Acquire);
        let tail = self.tail.value.load(Ordering::Acquire);
        tail.wrapping_sub(head).min(N)
    }

    /// Returns `true` if the ring buffer contains no items.
    #[inline]
    pub fn is_empty(&self) -> bool {
        let head = self.head.value.load(Ordering::Acquire);
        let tail = self.tail.value.load(Ordering::Acquire);
        tail == head
    }

    /// Returns `true` if the ring buffer is at full capacity (`N`).
    #[inline]
    pub fn is_full(&self) -> bool {
        let head = self.head.value.load(Ordering::Acquire);
        let tail = self.tail.value.load(Ordering::Acquire);
        tail.wrapping_sub(head) >= N
    }

    /// Splits exclusive access into separate `Send + !Sync` borrowed producer and consumer handles.
    #[inline]
    pub fn split(&mut self) -> (SpscProducer<'_, T, N>, SpscConsumer<'_, T, N>) {
        (
            SpscProducer {
                ring: self,
                _not_sync: PhantomData,
            },
            SpscConsumer {
                ring: self,
                _not_sync: PhantomData,
            },
        )
    }

    /// Consumes `self` into `'static` `Send + !Sync` producer and consumer handles backed by `Arc`.
    #[cfg(feature = "alloc")]
    #[inline]
    pub fn split_owned(self) -> (OwnedSpscProducer<T, N>, OwnedSpscConsumer<T, N>) {
        let shared = Arc::new(SharedSpsc(self));
        (
            OwnedSpscProducer {
                ring: Arc::clone(&shared),
                _not_sync: PhantomData,
            },
            OwnedSpscConsumer {
                ring: shared,
                _not_sync: PhantomData,
            },
        )
    }
}

impl<T, const N: usize> Default for SpscRingBuffer<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> Drop for SpscRingBuffer<T, N> {
    fn drop(&mut self) {
        let mut head = *self.head.value.get_mut();
        let tail = *self.tail.value.get_mut();
        while head != tail {
            let slot = self.buf[head & Self::MASK].get_mut();
            // SAFETY: Every slot in `[head, tail)` was initialized by `try_push_inner` and not
            // yet popped, and `&mut self` guarantees exclusive access during `Drop`.
            unsafe {
                slot.assume_init_drop();
            }
            head = head.wrapping_add(1);
        }
    }
}

/// Typed single-producer endpoint (`Send + !Sync`) borrowing an [`SpscRingBuffer`].
pub struct SpscProducer<'a, T, const N: usize> {
    ring: &'a SpscRingBuffer<T, N>,
    _not_sync: PhantomData<Cell<()>>,
}

// SAFETY: `SpscProducer` is `!Sync` and uniquely holds the producer role while `ring` is
// borrowed mutably, so moving it to another thread is sound whenever `T: Send`.
unsafe impl<T: Send, const N: usize> Send for SpscProducer<'_, T, N> {}

impl<T, const N: usize> SpscProducer<'_, T, N> {
    #[inline]
    pub fn try_push(&mut self, item: T) -> Result<(), T> {
        self.ring.try_push_inner(item)
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        self.ring.capacity()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.ring.is_full()
    }
}

/// Typed single-consumer endpoint (`Send + !Sync`) borrowing an [`SpscRingBuffer`].
pub struct SpscConsumer<'a, T, const N: usize> {
    ring: &'a SpscRingBuffer<T, N>,
    _not_sync: PhantomData<Cell<()>>,
}

// SAFETY: `SpscConsumer` is `!Sync` and uniquely holds the consumer role while `ring` is
// borrowed mutably, so moving it to another thread is sound whenever `T: Send`.
unsafe impl<T: Send, const N: usize> Send for SpscConsumer<'_, T, N> {}

impl<T, const N: usize> SpscConsumer<'_, T, N> {
    #[inline]
    pub fn try_pop(&mut self) -> Option<T> {
        self.ring.try_pop_inner()
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        self.ring.capacity()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.ring.is_full()
    }
}

#[cfg(feature = "alloc")]
struct SharedSpsc<T, const N: usize>(SpscRingBuffer<T, N>);

// SAFETY: `SharedSpsc` is module-private and constructed only inside `split_owned`, which
// produces exactly one `OwnedSpscProducer` (`!Sync`, non-`Clone`, `&mut self` push) and
// one `OwnedSpscConsumer` (`!Sync`, non-`Clone`, `&mut self` pop).
#[cfg(feature = "alloc")]
unsafe impl<T: Send, const N: usize> Sync for SharedSpsc<T, N> {}

/// Owned (`'static`) single-producer endpoint (`Send + !Sync`) created via
/// [`SpscRingBuffer::split_owned`].
#[cfg(feature = "alloc")]
pub struct OwnedSpscProducer<T, const N: usize> {
    ring: Arc<SharedSpsc<T, N>>,
    _not_sync: PhantomData<Cell<()>>,
}

#[cfg(feature = "alloc")]
impl<T, const N: usize> OwnedSpscProducer<T, N> {
    #[inline]
    pub fn try_push(&mut self, item: T) -> Result<(), T> {
        self.ring.0.try_push_inner(item)
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        let () = SpscRingBuffer::<T, N>::VALIDATE_CAPACITY;
        N
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ring.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ring.0.is_empty()
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.ring.0.is_full()
    }
}

/// Owned (`'static`) single-consumer endpoint (`Send + !Sync`) created via
/// [`SpscRingBuffer::split_owned`].
#[cfg(feature = "alloc")]
pub struct OwnedSpscConsumer<T, const N: usize> {
    ring: Arc<SharedSpsc<T, N>>,
    _not_sync: PhantomData<Cell<()>>,
}

#[cfg(feature = "alloc")]
impl<T, const N: usize> OwnedSpscConsumer<T, N> {
    #[inline]
    pub fn try_pop(&mut self) -> Option<T> {
        self.ring.0.try_pop_inner()
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        let () = SpscRingBuffer::<T, N>::VALIDATE_CAPACITY;
        N
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ring.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ring.0.is_empty()
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.ring.0.is_full()
    }
}
