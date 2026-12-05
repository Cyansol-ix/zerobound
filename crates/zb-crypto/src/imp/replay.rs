use zb_proto::PacketSlot;

use crate::contract::{AntiReplayWindow, CryptoError, SessionAead};

/// Reconstructs a full 64-bit monotonic packet sequence number from a 32-bit wire sequence
/// number and the highest authenticated 64-bit sequence number seen so far.
///
/// Handles both forward wrap-around across 2^32 boundaries and delayed out-of-order packets
/// arriving from just before the wrap boundary.
#[inline]
pub const fn expand_seq_64(highest_seq: u64, wire_seq_32: u32) -> u64 {
    const WIN: u64 = 1u64 << 32;
    const HALF_WIN: u64 = 1u64 << 31;

    let expected = highest_seq.saturating_add(1);
    let candidate = (expected & !0xFFFF_FFFFu64) | (wire_seq_32 as u64);

    if candidate < expected && (expected - candidate) >= HALF_WIN && candidate <= (u64::MAX - WIN) {
        candidate + WIN
    } else if candidate > expected && (candidate - expected) > HALF_WIN && candidate >= WIN {
        candidate - WIN
    } else {
        candidate
    }
}

/// Strict two-phase 128-bit anti-replay tracker (`pre_check` -> AEAD verify -> `commit`).
///
/// Guarantees that unauthenticated packets with forged high sequence numbers can NEVER
/// advance `highest_seq` or pollute the sliding window bitmap (DoS protection).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AntiReplayTracker {
    window: AntiReplayWindow,
}

impl AntiReplayTracker {
    #[inline]
    pub const fn new() -> Self {
        Self {
            window: AntiReplayWindow {
                highest_seq: 0,
                bitmap: 0,
                initialized: false,
            },
        }
    }

    #[inline]
    pub const fn from_window(window: AntiReplayWindow) -> Self {
        Self { window }
    }

    #[inline]
    pub const fn window(&self) -> &AntiReplayWindow {
        &self.window
    }

    #[inline]
    pub const fn highest_seq(&self) -> u64 {
        self.window.highest_seq
    }

    #[inline]
    pub const fn is_initialized(&self) -> bool {
        self.window.initialized
    }

    /// Expands a 32-bit wire sequence number relative to the currently authenticated `highest_seq`.
    #[inline]
    pub const fn expand_wire_seq(&self, wire_seq_32: u32) -> u64 {
        if !self.window.initialized {
            wire_seq_32 as u64
        } else {
            expand_seq_64(self.window.highest_seq, wire_seq_32)
        }
    }

    /// Phase 1 (read-only): checks whether `full_seq_64` is eligible for decryption.
    ///
    /// NEVER mutates internal window state.
    #[inline]
    pub const fn pre_check(&self, full_seq_64: u64) -> bool {
        if !self.window.initialized {
            return true;
        }
        if full_seq_64 > self.window.highest_seq {
            return true;
        }
        let diff = self.window.highest_seq - full_seq_64;
        if diff >= 128 {
            return false;
        }
        (self.window.bitmap & (1u128 << diff)) == 0
    }

    /// Phase 2 (state mutation): records `full_seq_64` in the 128-bit sliding window.
    ///
    /// MUST be called ONLY AFTER the packet's AEAD authentication tag has verified 100%.
    #[inline]
    pub fn commit(&mut self, full_seq_64: u64) {
        if !self.window.initialized {
            self.window.highest_seq = full_seq_64;
            self.window.bitmap = 1u128;
            self.window.initialized = true;
            return;
        }
        if full_seq_64 > self.window.highest_seq {
            let shift = full_seq_64 - self.window.highest_seq;
            self.window.bitmap = if shift >= 128 {
                1u128
            } else {
                (self.window.bitmap << shift) | 1u128
            };
            self.window.highest_seq = full_seq_64;
        } else {
            let diff = self.window.highest_seq - full_seq_64;
            if diff < 128 {
                self.window.bitmap |= 1u128 << diff;
            }
        }
    }

    /// Executes the complete DoS-safe receive path:
    /// 1. Read-only `pre_check(full_seq_64)`
    /// 2. Zero-allocation in-place AEAD verification & decryption
    /// 3. `commit(full_seq_64)` ONLY if AEAD authentication succeeds.
    #[inline]
    pub fn decrypt_and_commit<C: SessionAead + ?Sized>(
        &mut self,
        cipher: &C,
        slot: &mut PacketSlot,
        aad_len: usize,
        ciphertext_with_tag_len: usize,
        nonce: &[u8; 12],
        full_seq_64: u64,
    ) -> Result<usize, CryptoError> {
        if !self.pre_check(full_seq_64) {
            return Err(CryptoError::ReplayRejected(full_seq_64));
        }
        let plaintext_len =
            cipher.decrypt_in_place(slot, aad_len, ciphertext_with_tag_len, nonce)?;
        self.commit(full_seq_64);
        Ok(plaintext_len)
    }
}
