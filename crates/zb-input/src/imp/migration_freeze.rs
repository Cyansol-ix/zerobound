//! Zero-allocation `600 ms` 0-RTT path-migration input freeze buffer (`MigrationInputFreezeBuffer`).
//!
//! During Wi-Fi <-> 5G 0-RTT migration or Relay-to-P2P upgrade windows (`< 600 ms`), real-time
//! input injection is frozen so in-flight discrete keys are not dropped, relative mouse deltas and
//! scroll wheel deltas are coalesced without cursor jump or ring eviction, stale intermediate
//! absolute mouse coordinates are deduplicated, and the normal `300 ms` stuck-key watchdog is
//! paused.
//!
//! Even under extreme burst load exceeding the 64-slot discrete FIFO ring, zero-allocation stack
//! bitsets (`buffered_key_touched`/`buffered_key_desired` and `buffered_mouse_touched`/
//! `buffered_mouse_desired`) preserve the authoritative final press/release state for every
//! keyboard HID code and mouse button and reconcile any evicted `KeyUp`/`MouseUp` during
//! `on_migration_complete`, mathematically guaranteeing zero stuck keys.
//!
//! If migration fails to recover within `MIGRATION_HOLD_MS` (`600 ms`), all buffered events are
//! immediately discarded and `InputWatchdog::force_release_all` -> `InputInjector::release_all_keys`
//! is invoked unconditionally to guarantee zero stuck keys.

use crate::contract::{
    GamepadState, HidKeyCode, InputError, InputEvent, InputInjector, MAX_GAMEPAD_SLOTS,
    MIGRATION_HOLD_MS, PressedKeysBitset,
};
use crate::imp::watchdog::{InputWatchdog, ReleaseSummary, WatchdogAction};
use zb_proto::PathState;

/// Fixed pre-allocated FIFO ring capacity for discrete key & mouse-button events buffered during
/// 0-RTT migration.
pub const MIGRATION_FREEZE_CAPACITY: usize = 64;

/// Result of submitting an [`InputEvent`] through [`MigrationInputFreezeBuffer::submit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreezeSubmitOutcome {
    /// Not migrating: event was injected immediately and recorded by `InputWatchdog`.
    InjectedImmediately,
    /// Migrating within `< 600 ms`: event was buffered/coalesced without injecting yet.
    Buffered,
    /// Migration window exceeded `>= 600 ms`: buffered events were discarded and all held keys released.
    TimedOutReleased {
        discarded_discrete: usize,
        release_summary: ReleaseSummary,
    },
}

/// Summary returned when migration completes (or expires) during [`MigrationInputFreezeBuffer::on_migration_complete`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FreezeFlushSummary {
    pub flushed_discrete: usize,
    pub overflow_reconciled_keys: u16,
    pub overflow_reconciled_mouse_buttons: u8,
    pub coalesced_rel_dx: i32,
    pub coalesced_rel_dy: i32,
    pub flushed_rel_events: usize,
    pub coalesced_wheel_dx: i32,
    pub coalesced_wheel_dy: i32,
    pub flushed_wheel_events: usize,
    pub flushed_abs: bool,
    pub dropped_stale_abs: u32,
    pub flushed_gamepads: usize,
    pub overflow_drops: u32,
    pub timed_out: bool,
    pub discarded_discrete: usize,
    pub release_summary: Option<ReleaseSummary>,
}

/// Outcome returned by [`MigrationInputFreezeBuffer::tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreezeTickOutcome {
    /// Freeze window is active (`elapsed_ms < max_freeze_ms`); normal `300 ms` watchdog is paused.
    Holding {
        elapsed_ms: u64,
        buffered_discrete: usize,
    },
    /// Freeze window expired (`>= 600 ms`); pending events discarded and `release_all_keys()` executed.
    TimeoutReleased {
        discarded_discrete: usize,
        release_summary: ReleaseSummary,
    },
    /// Not frozen: delegated directly to [`InputWatchdog::tick`] (`300 ms` active protection).
    ActiveWatchdog(WatchdogAction),
}

/// Fixed-capacity, zero-heap-allocation input freeze buffer for 0-RTT migration windows (`<= 600 ms`).
#[derive(Debug, Clone)]
pub struct MigrationInputFreezeBuffer {
    frozen: bool,
    freeze_started_ms: u64,
    max_freeze_ms: u64,
    discrete_ring: [Option<InputEvent>; MIGRATION_FREEZE_CAPACITY],
    ring_head: usize,
    ring_len: usize,
    overflow_drops: u32,
    buffered_key_touched: PressedKeysBitset,
    buffered_key_desired: PressedKeysBitset,
    buffered_mouse_touched: u8,
    buffered_mouse_desired: u8,
    pending_rel_dx: i32,
    pending_rel_dy: i32,
    has_pending_rel: bool,
    pending_wheel_dx: i32,
    pending_wheel_dy: i32,
    has_pending_wheel: bool,
    latest_abs_pos: Option<(u32, u32)>,
    dropped_stale_abs: u32,
    latest_gamepads: [Option<GamepadState>; MAX_GAMEPAD_SLOTS as usize],
}

impl Default for MigrationInputFreezeBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl MigrationInputFreezeBuffer {
    /// Creates a new freeze buffer with the contract `MIGRATION_HOLD_MS` (`600 ms`) timeout.
    #[inline]
    pub const fn new() -> Self {
        Self::with_max_freeze_ms(MIGRATION_HOLD_MS)
    }

    /// Creates a freeze buffer with a custom upper bound (clamped to `1..=MIGRATION_HOLD_MS`).
    #[inline]
    pub const fn with_max_freeze_ms(max_freeze_ms: u64) -> Self {
        let clamped = if max_freeze_ms == 0 {
            1
        } else if max_freeze_ms > MIGRATION_HOLD_MS {
            MIGRATION_HOLD_MS
        } else {
            max_freeze_ms
        };
        Self {
            frozen: false,
            freeze_started_ms: 0,
            max_freeze_ms: clamped,
            discrete_ring: [None; MIGRATION_FREEZE_CAPACITY],
            ring_head: 0,
            ring_len: 0,
            overflow_drops: 0,
            buffered_key_touched: PressedKeysBitset::new(),
            buffered_key_desired: PressedKeysBitset::new(),
            buffered_mouse_touched: 0,
            buffered_mouse_desired: 0,
            pending_rel_dx: 0,
            pending_rel_dy: 0,
            has_pending_rel: false,
            pending_wheel_dx: 0,
            pending_wheel_dy: 0,
            has_pending_wheel: false,
            latest_abs_pos: None,
            dropped_stale_abs: 0,
            latest_gamepads: [None; MAX_GAMEPAD_SLOTS as usize],
        }
    }

    #[inline]
    pub const fn is_frozen(&self) -> bool {
        self.frozen
    }

    #[inline]
    pub const fn max_freeze_ms(&self) -> u64 {
        self.max_freeze_ms
    }

    #[inline]
    pub const fn freeze_started_ms(&self) -> u64 {
        self.freeze_started_ms
    }

    #[inline]
    pub const fn buffered_discrete_len(&self) -> usize {
        self.ring_len
    }

    #[inline]
    pub const fn pending_rel_delta(&self) -> (i32, i32) {
        (self.pending_rel_dx, self.pending_rel_dy)
    }

    #[inline]
    pub const fn pending_wheel_delta(&self) -> (i32, i32) {
        (self.pending_wheel_dx, self.pending_wheel_dy)
    }

    #[inline]
    pub const fn latest_abs_pos(&self) -> Option<(u32, u32)> {
        self.latest_abs_pos
    }

    #[inline]
    pub const fn dropped_stale_abs(&self) -> u32 {
        self.dropped_stale_abs
    }

    #[inline]
    pub const fn overflow_drops(&self) -> u32 {
        self.overflow_drops
    }

    /// Enters the 0-RTT migration freeze window at `now_ms`.
    #[inline]
    pub fn begin_freeze(&mut self, now_ms: u64) {
        if !self.frozen {
            self.clear_buffers();
            self.frozen = true;
            self.freeze_started_ms = now_ms;
        }
    }

    /// Enters the 0-RTT migration freeze window and transitions `watchdog` into `path_state`
    /// (`PathMigrating` or `RelayToP2pUpgrade`) so the normal `300 ms` active timeout is paused.
    #[inline]
    pub fn begin_freeze_with_watchdog(
        &mut self,
        watchdog: &mut InputWatchdog,
        path_state: PathState,
        now_ms: u64,
    ) {
        let effective_state = match path_state {
            PathState::Active => PathState::PathMigrating,
            other => other,
        };
        watchdog.set_path_state(effective_state, now_ms);
        self.begin_freeze(now_ms);
    }

    /// Submits an [`InputEvent`]:
    /// - When not frozen: updates `watchdog` and injects immediately.
    /// - When frozen within `< 600 ms`: buffers key/mouse-button events in FIFO order (while
    ///   tracking authoritative bitsets for overflow safety), coalesces relative mouse and scroll
    ///   wheel deltas, deduplicates absolute mouse positions to latest-only, and tracks latest
    ///   per-slot gamepad reports — all with zero heap allocation.
    /// - When frozen `>= 600 ms`: immediately discards pending events and triggers
    ///   `watchdog.force_release_all(injector)` (`release_all_keys()`).
    pub fn submit(
        &mut self,
        event: InputEvent,
        now_ms: u64,
        watchdog: &mut InputWatchdog,
        injector: &dyn InputInjector,
    ) -> Result<FreezeSubmitOutcome, InputError> {
        if !self.frozen {
            Self::record_and_inject(event, now_ms, watchdog, injector)?;
            return Ok(FreezeSubmitOutcome::InjectedImmediately);
        }

        if now_ms.saturating_sub(self.freeze_started_ms) >= self.max_freeze_ms {
            let (discarded, release_summary) = self.abort_timeout_release(now_ms, watchdog, injector);
            return Ok(FreezeSubmitOutcome::TimedOutReleased {
                discarded_discrete: discarded,
                release_summary,
            });
        }

        self.buffer_event_in_place(event);
        Ok(FreezeSubmitOutcome::Buffered)
    }

    /// Evaluates the freeze deadline (or delegates to the `300 ms` active watchdog when unfrozen).
    pub fn tick(
        &mut self,
        now_ms: u64,
        watchdog: &mut InputWatchdog,
        injector: &dyn InputInjector,
    ) -> FreezeTickOutcome {
        if !self.frozen {
            return FreezeTickOutcome::ActiveWatchdog(watchdog.tick(now_ms, injector));
        }

        let elapsed_ms = now_ms.saturating_sub(self.freeze_started_ms);
        if elapsed_ms >= self.max_freeze_ms {
            let (discarded_discrete, release_summary) =
                self.abort_timeout_release(now_ms, watchdog, injector);
            return FreezeTickOutcome::TimeoutReleased {
                discarded_discrete,
                release_summary,
            };
        }

        FreezeTickOutcome::Holding {
            elapsed_ms,
            buffered_discrete: self.ring_len,
        }
    }

    /// Completes 0-RTT migration at `now_ms`.
    ///
    /// - If `elapsed < 600 ms`: exits freeze, switches `watchdog` back to `PathState::Active`,
    ///   flushes buffered discrete events in strict FIFO order, reconciles any overflow-evicted
    ///   key/mouse-button state via stack bitsets (guaranteeing no lost `KeyUp`/`MouseUp`),
    ///   injects coalesced relative mouse & scroll wheel deltas, injects only the latest
    ///   deduplicated absolute cursor position, and flushes latest gamepad snapshots.
    ///   Always clears residual buffer state before returning even if `injector.inject` errors.
    /// - If `elapsed >= 600 ms`: discards all buffered events and executes `release_all_keys()`.
    pub fn on_migration_complete(
        &mut self,
        now_ms: u64,
        watchdog: &mut InputWatchdog,
        injector: &dyn InputInjector,
    ) -> Result<FreezeFlushSummary, InputError> {
        if !self.frozen {
            watchdog.set_path_state(PathState::Active, now_ms);
            return Ok(FreezeFlushSummary::default());
        }

        if now_ms.saturating_sub(self.freeze_started_ms) >= self.max_freeze_ms {
            let (discarded_discrete, release_summary) =
                self.abort_timeout_release(now_ms, watchdog, injector);
            return Ok(FreezeFlushSummary {
                timed_out: true,
                discarded_discrete,
                release_summary: Some(release_summary),
                ..FreezeFlushSummary::default()
            });
        }

        self.frozen = false;
        watchdog.set_path_state(PathState::Active, now_ms);
        watchdog.on_input_activity(now_ms);

        let result = self.flush_buffered_events_inner(now_ms, watchdog, injector);
        self.clear_buffers();
        result
    }

    fn flush_buffered_events_inner(
        &mut self,
        now_ms: u64,
        watchdog: &mut InputWatchdog,
        injector: &dyn InputInjector,
    ) -> Result<FreezeFlushSummary, InputError> {
        let had_overflow = self.overflow_drops > 0;
        let key_touched = self.buffered_key_touched;
        let key_desired = self.buffered_key_desired;
        let mouse_touched = self.buffered_mouse_touched;
        let mouse_desired = self.buffered_mouse_desired;

        let mut summary = FreezeFlushSummary {
            coalesced_rel_dx: self.pending_rel_dx,
            coalesced_rel_dy: self.pending_rel_dy,
            coalesced_wheel_dx: self.pending_wheel_dx,
            coalesced_wheel_dy: self.pending_wheel_dy,
            dropped_stale_abs: self.dropped_stale_abs,
            overflow_drops: self.overflow_drops,
            ..FreezeFlushSummary::default()
        };

        // 1. Drain buffered discrete key / mouse-button events in strict FIFO order.
        while self.ring_len > 0 {
            let idx = self.ring_head;
            self.ring_head = (self.ring_head + 1) % MIGRATION_FREEZE_CAPACITY;
            self.ring_len -= 1;
            if let Some(ev) = self.discrete_ring[idx].take() {
                Self::record_and_inject(ev, now_ms, watchdog, injector)?;
                summary.flushed_discrete += 1;
            }
        }

        // 2. If 64-slot ring overflow occurred, reconcile authoritative touched key & mouse
        //    bitsets against `watchdog` so evicted KeyUp/MouseUp/KeyDown transitions never stick.
        if had_overflow {
            // Release keys whose desired state is UP (`0`) while watchdog still marks them pressed (`1`).
            for word_idx in (0..4usize).rev() {
                let mut to_release = key_touched.words[word_idx]
                    & !key_desired.words[word_idx]
                    & watchdog.pressed_keys().words[word_idx];
                while to_release != 0 {
                    let bit = 63 - to_release.leading_zeros() as usize;
                    let hid = ((word_idx << 6) | bit) as u8;
                    Self::record_and_inject(
                        InputEvent::Key {
                            hid: HidKeyCode(hid),
                            pressed: false,
                            modifiers: 0,
                        },
                        now_ms,
                        watchdog,
                        injector,
                    )?;
                    summary.overflow_reconciled_keys += 1;
                    to_release &= !(1u64 << bit);
                }
            }

            // Press keys whose desired state is DOWN (`1`) while watchdog marks them released (`0`).
            for word_idx in 0..4usize {
                let mut to_press = key_touched.words[word_idx]
                    & key_desired.words[word_idx]
                    & !watchdog.pressed_keys().words[word_idx];
                while to_press != 0 {
                    let bit = to_press.trailing_zeros() as usize;
                    let hid = ((word_idx << 6) | bit) as u8;
                    Self::record_and_inject(
                        InputEvent::Key {
                            hid: HidKeyCode(hid),
                            pressed: true,
                            modifiers: 0,
                        },
                        now_ms,
                        watchdog,
                        injector,
                    )?;
                    summary.overflow_reconciled_keys += 1;
                    to_press &= to_press - 1;
                }
            }

            // Release mouse buttons whose desired state is UP (`0`) while watchdog marks them pressed (`1`).
            let mouse_to_release = mouse_touched & !mouse_desired & watchdog.mouse_btn_mask();
            for bit in (0..8u8).rev() {
                if (mouse_to_release & (1u8 << bit)) != 0 {
                    Self::record_and_inject(
                        InputEvent::MouseButton {
                            button: bit,
                            pressed: false,
                        },
                        now_ms,
                        watchdog,
                        injector,
                    )?;
                    summary.overflow_reconciled_mouse_buttons += 1;
                }
            }

            // Press mouse buttons whose desired state is DOWN (`1`) while watchdog marks them released (`0`).
            let mouse_to_press = mouse_touched & mouse_desired & !watchdog.mouse_btn_mask();
            for bit in 0..8u8 {
                if (mouse_to_press & (1u8 << bit)) != 0 {
                    Self::record_and_inject(
                        InputEvent::MouseButton {
                            button: bit,
                            pressed: true,
                        },
                        now_ms,
                        watchdog,
                        injector,
                    )?;
                    summary.overflow_reconciled_mouse_buttons += 1;
                }
            }
        }

        // 3. Emit coalesced relative mouse delta (split safely into i16 chunks if large).
        if self.has_pending_rel && (self.pending_rel_dx != 0 || self.pending_rel_dy != 0) {
            let mut rem_dx = self.pending_rel_dx;
            let mut rem_dy = self.pending_rel_dy;
            while rem_dx != 0 || rem_dy != 0 {
                let step_dx = rem_dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                let step_dy = rem_dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                rem_dx -= step_dx as i32;
                rem_dy -= step_dy as i32;
                Self::record_and_inject(
                    InputEvent::MouseMoveRel {
                        dx: step_dx,
                        dy: step_dy,
                    },
                    now_ms,
                    watchdog,
                    injector,
                )?;
                summary.flushed_rel_events += 1;
            }
        }

        // 4. Emit coalesced scroll wheel delta (split safely into i16 chunks if large).
        if self.has_pending_wheel && (self.pending_wheel_dx != 0 || self.pending_wheel_dy != 0) {
            let mut rem_dx = self.pending_wheel_dx;
            let mut rem_dy = self.pending_wheel_dy;
            while rem_dx != 0 || rem_dy != 0 {
                let step_dx = rem_dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                let step_dy = rem_dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                rem_dx -= step_dx as i32;
                rem_dy -= step_dy as i32;
                Self::record_and_inject(
                    InputEvent::MouseWheel {
                        delta_x: step_dx,
                        delta_y: step_dy,
                    },
                    now_ms,
                    watchdog,
                    injector,
                )?;
                summary.flushed_wheel_events += 1;
            }
        }

        // 5. Emit only the latest absolute cursor position (stale intermediates discarded).
        if let Some((norm_x, norm_y)) = self.latest_abs_pos.take() {
            Self::record_and_inject(
                InputEvent::MouseMoveAbs { norm_x, norm_y },
                now_ms,
                watchdog,
                injector,
            )?;
            summary.flushed_abs = true;
        }

        // 6. Emit latest per-slot gamepad states.
        for slot in &mut self.latest_gamepads {
            if let Some(gp) = slot.take() {
                Self::record_and_inject(InputEvent::Gamepad(gp), now_ms, watchdog, injector)?;
                summary.flushed_gamepads += 1;
            }
        }

        Ok(summary)
    }

    /// Cancels an active freeze window, discards all pending buffered inputs, and releases all keys.
    pub fn abort_and_release_all(
        &mut self,
        now_ms: u64,
        watchdog: &mut InputWatchdog,
        injector: &dyn InputInjector,
    ) -> (usize, ReleaseSummary) {
        self.abort_timeout_release(now_ms, watchdog, injector)
    }

    #[inline]
    fn buffer_event_in_place(&mut self, event: InputEvent) {
        match event {
            InputEvent::MouseMoveRel { dx, dy } => {
                self.pending_rel_dx = self.pending_rel_dx.saturating_add(dx as i32);
                self.pending_rel_dy = self.pending_rel_dy.saturating_add(dy as i32);
                self.has_pending_rel = true;
            }
            InputEvent::MouseWheel { delta_x, delta_y } => {
                self.pending_wheel_dx = self.pending_wheel_dx.saturating_add(delta_x as i32);
                self.pending_wheel_dy = self.pending_wheel_dy.saturating_add(delta_y as i32);
                self.has_pending_wheel = true;
            }
            InputEvent::MouseMoveAbs { norm_x, norm_y } => {
                if self.latest_abs_pos.is_some() {
                    self.dropped_stale_abs = self.dropped_stale_abs.saturating_add(1);
                }
                self.latest_abs_pos = Some((norm_x, norm_y));
            }
            InputEvent::Gamepad(gp) => {
                let slot = gp.slot_index as usize;
                if slot < MAX_GAMEPAD_SLOTS as usize {
                    self.latest_gamepads[slot] = Some(gp);
                }
            }
            discrete @ InputEvent::Key { hid, pressed, .. } => {
                self.buffered_key_touched.set(hid.0, true);
                self.buffered_key_desired.set(hid.0, pressed);
                self.push_discrete_ring(discrete);
            }
            discrete @ InputEvent::MouseButton { button, pressed } => {
                if button < 8 {
                    let bit = 1u8 << button;
                    self.buffered_mouse_touched |= bit;
                    if pressed {
                        self.buffered_mouse_desired |= bit;
                    } else {
                        self.buffered_mouse_desired &= !bit;
                    }
                }
                self.push_discrete_ring(discrete);
            }
        }
    }

    #[inline]
    fn push_discrete_ring(&mut self, discrete: InputEvent) {
        if self.ring_len == MIGRATION_FREEZE_CAPACITY {
            self.ring_head = (self.ring_head + 1) % MIGRATION_FREEZE_CAPACITY;
            self.ring_len -= 1;
            self.overflow_drops = self.overflow_drops.saturating_add(1);
        }
        let tail = (self.ring_head + self.ring_len) % MIGRATION_FREEZE_CAPACITY;
        self.discrete_ring[tail] = Some(discrete);
        self.ring_len += 1;
    }

    fn abort_timeout_release(
        &mut self,
        now_ms: u64,
        watchdog: &mut InputWatchdog,
        injector: &dyn InputInjector,
    ) -> (usize, ReleaseSummary) {
        let discarded = self.ring_len;
        self.frozen = false;
        self.clear_buffers();
        watchdog.set_path_state(PathState::Active, now_ms);
        let summary = watchdog.force_release_all(injector);
        (discarded, summary)
    }

    #[inline]
    fn clear_buffers(&mut self) {
        self.discrete_ring.fill(None);
        self.ring_head = 0;
        self.ring_len = 0;
        self.overflow_drops = 0;
        self.buffered_key_touched.clear();
        self.buffered_key_desired.clear();
        self.buffered_mouse_touched = 0;
        self.buffered_mouse_desired = 0;
        self.pending_rel_dx = 0;
        self.pending_rel_dy = 0;
        self.has_pending_rel = false;
        self.pending_wheel_dx = 0;
        self.pending_wheel_dy = 0;
        self.has_pending_wheel = false;
        self.latest_abs_pos = None;
        self.dropped_stale_abs = 0;
        self.latest_gamepads.fill(None);
    }

    #[inline]
    fn record_and_inject(
        event: InputEvent,
        now_ms: u64,
        watchdog: &mut InputWatchdog,
        injector: &dyn InputInjector,
    ) -> Result<(), InputError> {
        match event {
            InputEvent::Key { hid, pressed, .. } => {
                watchdog.on_key_event(hid, pressed, now_ms);
            }
            InputEvent::MouseButton { button, pressed } => {
                watchdog.on_mouse_button(button, pressed, now_ms);
            }
            InputEvent::Gamepad(gp) => {
                watchdog.on_gamepad_state(gp, now_ms);
            }
            InputEvent::MouseMoveAbs { .. }
            | InputEvent::MouseMoveRel { .. }
            | InputEvent::MouseWheel { .. } => {
                watchdog.on_input_activity(now_ms);
            }
        }
        injector.inject(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::InputWatchdogPolicy;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockInjector {
        events: Mutex<Vec<InputEvent>>,
        release_all_calls: AtomicUsize,
        fail_on_inject: AtomicBool,
    }

    impl MockInjector {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                release_all_calls: AtomicUsize::new(0),
                fail_on_inject: AtomicBool::new(false),
            }
        }
    }

    impl InputInjector for MockInjector {
        fn inject(&self, event: InputEvent) -> Result<(), InputError> {
            if self.fail_on_inject.load(Ordering::Acquire) {
                return Err(InputError::InjectionFailed {
                    code: -1,
                    msg: "simulated injection error".into(),
                });
            }
            self.events.lock().unwrap().push(event);
            Ok(())
        }

        fn ensure_virtual_gamepad(&mut self, _slot_index: u8) -> Result<(), InputError> {
            Ok(())
        }

        fn remove_virtual_gamepad(&mut self, _slot_index: u8) -> Result<(), InputError> {
            Ok(())
        }

        fn release_all_keys(&self) {
            self.release_all_calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn migration_recovery_within_600ms_flushes_fifo_coalesces_rel_wheel_and_dedupes_abs() {
        let mut watchdog = InputWatchdog::new(InputWatchdogPolicy::default(), 1_000);
        let mut freeze = MigrationInputFreezeBuffer::new();
        let injector = MockInjector::new();

        // Hold W before migration begins.
        let out = freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x1A),
                    pressed: true,
                    modifiers: 0,
                },
                1_000,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        assert_eq!(out, FreezeSubmitOutcome::InjectedImmediately);
        assert_eq!(injector.events.lock().unwrap().len(), 1);

        // Start 0-RTT migration at t=1_010 ms.
        freeze.begin_freeze_with_watchdog(&mut watchdog, PathState::PathMigrating, 1_010);
        assert!(freeze.is_frozen());
        assert!(watchdog.is_migrating());

        // Advance past normal 300ms active threshold (e.g. +350ms -> t=1_360ms): must NOT release!
        assert_eq!(
            freeze.tick(1_360, &mut watchdog, &injector),
            FreezeTickOutcome::Holding {
                elapsed_ms: 350,
                buffered_discrete: 0,
            }
        );
        assert_eq!(injector.release_all_calls.load(Ordering::Relaxed), 0);
        assert!(watchdog.pressed_keys().is_pressed(0x1A));

        // Buffer keys, relative deltas, wheel deltas, and multiple stale absolute cursor positions.
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x04),
                    pressed: true,
                    modifiers: 0,
                },
                1_370,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x07),
                    pressed: true,
                    modifiers: 0,
                },
                1_375,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseMoveRel { dx: 12, dy: -5 },
                1_380,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseMoveRel { dx: 8, dy: 15 },
                1_385,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseWheel {
                    delta_x: 0,
                    delta_y: 120,
                },
                1_385,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseWheel {
                    delta_x: 15,
                    delta_y: 240,
                },
                1_386,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        // MouseWheel must NOT consume discrete ring slots!
        assert_eq!(freeze.buffered_discrete_len(), 2);

        freeze
            .submit(
                InputEvent::MouseMoveAbs {
                    norm_x: 100_000,
                    norm_y: 200_000,
                },
                1_386,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseMoveAbs {
                    norm_x: 500_000,
                    norm_y: 600_000,
                },
                1_388,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseMoveAbs {
                    norm_x: 750_000,
                    norm_y: 850_000,
                },
                1_390,
                &mut watchdog,
                &injector,
            )
            .unwrap();

        // Nothing new injected while frozen.
        assert_eq!(injector.events.lock().unwrap().len(), 1);

        // Migration completes at t=1_400ms (elapsed=390ms < 600ms).
        let summary = freeze
            .on_migration_complete(1_400, &mut watchdog, &injector)
            .unwrap();
        assert!(!summary.timed_out);
        assert_eq!(summary.flushed_discrete, 2);
        assert_eq!(summary.coalesced_rel_dx, 20);
        assert_eq!(summary.coalesced_rel_dy, 10);
        assert_eq!(summary.flushed_rel_events, 1);
        assert_eq!(summary.coalesced_wheel_dx, 15);
        assert_eq!(summary.coalesced_wheel_dy, 360);
        assert_eq!(summary.flushed_wheel_events, 1);
        assert!(summary.flushed_abs);
        assert_eq!(summary.dropped_stale_abs, 2);
        assert!(!freeze.is_frozen());
        assert!(!watchdog.is_migrating());

        let events = injector.events.lock().unwrap();
        assert_eq!(events.len(), 6);
        assert_eq!(
            events[1],
            InputEvent::Key {
                hid: HidKeyCode(0x04),
                pressed: true,
                modifiers: 0,
            }
        );
        assert_eq!(
            events[2],
            InputEvent::Key {
                hid: HidKeyCode(0x07),
                pressed: true,
                modifiers: 0,
            }
        );
        assert_eq!(events[3], InputEvent::MouseMoveRel { dx: 20, dy: 10 });
        assert_eq!(
            events[4],
            InputEvent::MouseWheel {
                delta_x: 15,
                delta_y: 360,
            }
        );
        assert_eq!(
            events[5],
            InputEvent::MouseMoveAbs {
                norm_x: 750_000,
                norm_y: 850_000,
            }
        );
    }

    #[test]
    fn overflow_beyond_64_slots_reconciles_evicted_key_up_and_mouse_up_without_stuck_keys() {
        let mut watchdog = InputWatchdog::new(InputWatchdogPolicy::default(), 5_000);
        let mut freeze = MigrationInputFreezeBuffer::new();
        let injector = MockInjector::new();

        // Hold W (0x1A) and Left Mouse Button (0) before migration freeze.
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x1A),
                    pressed: true,
                    modifiers: 0,
                },
                5_000,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseButton {
                    button: 0,
                    pressed: true,
                },
                5_001,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        assert!(watchdog.pressed_keys().is_pressed(0x1A));
        assert_eq!(watchdog.mouse_btn_mask(), 0x01);

        // Begin migration freeze.
        freeze.begin_freeze_with_watchdog(&mut watchdog, PathState::PathMigrating, 5_010);

        // User releases W and Left Mouse Button immediately at start of freeze window.
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x1A),
                    pressed: false,
                    modifiers: 0,
                },
                5_015,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseButton {
                    button: 0,
                    pressed: false,
                },
                5_016,
                &mut watchdog,
                &injector,
            )
            .unwrap();

        // Flood > 64 other discrete key events + high-rate scroll wheel events to evict slots 0 & 1!
        for i in 0..80u8 {
            let hid = 0x04 + (i % 10); // A..J (excluding W = 0x1A)
            let pressed = (i % 2) == 0;
            freeze
                .submit(
                    InputEvent::Key {
                        hid: HidKeyCode(hid),
                        pressed,
                        modifiers: 0,
                    },
                    5_020 + i as u64,
                    &mut watchdog,
                    &injector,
                )
                .unwrap();
            freeze
                .submit(
                    InputEvent::MouseWheel {
                        delta_x: 0,
                        delta_y: -120,
                    },
                    5_020 + i as u64,
                    &mut watchdog,
                    &injector,
                )
                .unwrap();
        }
        assert!(freeze.overflow_drops() >= 18);

        // Recover within < 600ms -> W and Left Mouse Button MUST be reconciled to released!
        let summary = freeze
            .on_migration_complete(5_150, &mut watchdog, &injector)
            .unwrap();
        assert!(!summary.timed_out);
        assert!(summary.overflow_drops >= 18);
        assert!(summary.overflow_reconciled_keys >= 1);
        assert_eq!(summary.overflow_reconciled_mouse_buttons, 1);
        assert_eq!(summary.coalesced_wheel_dy, -120 * 80);
        assert!(!watchdog.pressed_keys().is_pressed(0x1A));
        assert_eq!(watchdog.mouse_btn_mask(), 0);
    }

    #[test]
    fn migration_complete_clears_buffers_even_when_injector_errors() {
        let mut watchdog = InputWatchdog::new(InputWatchdogPolicy::default(), 7_000);
        let mut freeze = MigrationInputFreezeBuffer::new();
        let injector = MockInjector::new();

        freeze.begin_freeze_with_watchdog(&mut watchdog, PathState::PathMigrating, 7_000);
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x04),
                    pressed: true,
                    modifiers: 0,
                },
                7_010,
                &mut watchdog,
                &injector,
            )
            .unwrap();
        freeze
            .submit(
                InputEvent::MouseMoveRel { dx: 10, dy: 20 },
                7_015,
                &mut watchdog,
                &injector,
            )
            .unwrap();

        injector.fail_on_inject.store(true, Ordering::Release);
        let err = freeze.on_migration_complete(7_040, &mut watchdog, &injector);
        assert!(err.is_err());
        assert!(!freeze.is_frozen());
        assert_eq!(freeze.buffered_discrete_len(), 0);
        assert_eq!(freeze.pending_rel_delta(), (0, 0));
        assert_eq!(freeze.pending_wheel_delta(), (0, 0));
        assert_eq!(freeze.latest_abs_pos(), None);
    }

    #[test]
    fn migration_timeout_at_600ms_discards_buffered_and_releases_all_keys() {
        let mut watchdog = InputWatchdog::new(InputWatchdogPolicy::default(), 2_000);
        let mut freeze = MigrationInputFreezeBuffer::new();
        let injector = MockInjector::new();

        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x1A),
                    pressed: true,
                    modifiers: 0,
                },
                2_000,
                &mut watchdog,
                &injector,
            )
            .unwrap();

        freeze.begin_freeze_with_watchdog(&mut watchdog, PathState::PathMigrating, 2_050);
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0xE1),
                    pressed: true,
                    modifiers: 0,
                },
                2_100,
                &mut watchdog,
                &injector,
            )
            .unwrap();

        // Still holding at 2_050 + 599 = 2_649 ms
        assert_eq!(
            freeze.tick(2_649, &mut watchdog, &injector),
            FreezeTickOutcome::Holding {
                elapsed_ms: 599,
                buffered_discrete: 1,
            }
        );

        // Expires at 2_050 + 600 = 2_650 ms -> discards buffered Shift, releases held W + release_all_keys()
        let outcome = freeze.tick(2_650, &mut watchdog, &injector);
        match outcome {
            FreezeTickOutcome::TimeoutReleased {
                discarded_discrete,
                release_summary,
            } => {
                assert_eq!(discarded_discrete, 1);
                assert_eq!(release_summary.keys_released, 1);
            }
            other => panic!("expected TimeoutReleased, got {other:?}"),
        }

        assert!(!freeze.is_frozen());
        assert!(!watchdog.pressed_keys().any_pressed());
        assert_eq!(injector.release_all_calls.load(Ordering::Relaxed), 1);

        // Ensure buffered Shift (0xE1) was never injected.
        let events = injector.events.lock().unwrap();
        assert!(!events.iter().any(|ev| matches!(
            ev,
            InputEvent::Key {
                hid: HidKeyCode(0xE1),
                ..
            }
        )));
    }
}
