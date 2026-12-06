//! FPS / 3D Relative Mouse Heuristic Engine, Escape Chord Detector (`Ctrl+Alt+Shift` 800 ms),
//! WAN Client Delta Coalescer (`125 Hz` / `250 Hz`), and Host Arrival Jitter Smoother.
//!
//! Aligns with technical specification `03` §2.2, §2.4.4, and §2.5.2.
//! All structures in this module perform **zero heap allocations** on hot paths.

use crate::contract::PressedKeysBitset;
use crate::imp::scancode::hid;
use tracing::debug;

/// Sustained duration (ms) required before entering `MousePointerMode::Relative` (doc `03` §2.2.1).
pub const RELATIVE_ENTER_HOLD_MS: u64 = 50;

/// Maximum `ClipCursor` width/height (px) treated as a center-lock signal (doc `03` §2.2.1).
pub const CLIP_RECT_LOCK_MAX_PX: u32 = 16;

/// Minimum departure distance (px) from window center before checking for warp-back (doc `03` §2.2.1).
pub const WARP_DEPARTURE_MIN_PX: i32 = 10;

/// Maximum elapsed time (ms) after departure for a return-to-center to count as a game warp.
pub const WARP_RETURN_WINDOW_MS: u64 = 16;

/// Maximum pixel tolerance from window geometric center to count as warped to center (`<= 4 px`).
pub const WARP_CENTER_TOLERANCE_PX: i32 = 4;

/// Default latch window (ms) keeping the warp signal active across consecutive game frames.
pub const DEFAULT_WARP_LATCH_MS: u64 = 100;

/// Default grace period (ms) before leaving Relative mode when hidden cursor loses clip+warp signals.
pub const DEFAULT_RELATIVE_EXIT_GRACE_MS: u64 = 100;

/// Hold duration (ms) for the local non-passthrough Escape Chord (`Ctrl + Alt + Shift`, doc `03` §2.4.4).
pub const ESCAPE_CHORD_HOLD_MS: u64 = 800;

/// Default WAN client coalescing cadence for `125 Hz` (`8_000 us`).
pub const COALESCE_INTERVAL_125HZ_US: u64 = 8_000;

/// Default WAN client coalescing cadence for `250 Hz` (`4_000 us`).
pub const COALESCE_INTERVAL_250HZ_US: u64 = 4_000;

/// Default Host arrival jitter smoother micro-step interval (`1_000 us` = `1 ms`, 2..4 steps = `2..4 ms`).
pub const DEFAULT_SMOOTHER_STEP_INTERVAL_US: u64 = 1_000;

/// Default arrival spacing threshold (`1_500 us`) below which consecutive packets are treated as bunched.
pub const DEFAULT_BUNCH_THRESHOLD_US: u64 = 1_500;

/// Current pointer control mode on Host & Client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MousePointerMode {
    #[default]
    Absolute,
    Relative,
}

/// Snapshot of the 3 doc `03` §2.2.1 heuristic signals evaluated on a frame/event sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelativeSignals {
    /// Signal 1: OS cursor is hidden (`Visible == false`).
    pub cursor_hidden: bool,
    /// Signal 2: `ClipCursor` rect is `<= 16x16 px` or locked to the foreground window client area.
    pub clip_locked: bool,
    /// Signal 3: Cursor warped back within `<= 4 px` of center within `<= 16 ms` after `> 10 px` move.
    pub warp_to_center: bool,
}

impl RelativeSignals {
    #[inline]
    pub const fn active_count(self) -> u8 {
        (self.cursor_hidden as u8) + (self.clip_locked as u8) + (self.warp_to_center as u8)
    }

    /// Returns `true` when doc `03` §2.2.1 condition holds: `>= 2` signals OR hard `(hidden && warp)`.
    #[inline]
    pub const fn meets_trigger(self) -> bool {
        (self.cursor_hidden && self.warp_to_center) || self.active_count() >= 2
    }
}

/// Per-frame / per-event observation fed into `RelativeMouseHeuristic`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelativeHeuristicSample {
    pub now_ms: u64,
    pub cursor_visible: bool,
    /// Optional `(width, height)` of the OS `ClipCursor` rectangle in pixels.
    pub clip_rect_size: Option<(u32, u32)>,
    /// True when the OS clip rectangle is constrained tightly to the foreground window client area.
    pub clip_locked_to_window: bool,
    /// Current OS cursor position `(x, y)` in desktop pixels.
    pub cursor_pos: (i32, i32),
    /// Geometric center `(cx, cy)` of the foreground target window in desktop pixels.
    pub window_center: (i32, i32),
    /// True if remote input just moved the cursor during this sample (suppresses false warp detection).
    pub had_remote_mouse_input: bool,
}

/// Transition outcome returned by `RelativeMouseHeuristic::evaluate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeuristicEvalResult {
    pub mode: MousePointerMode,
    pub transitioned: bool,
    pub signals: RelativeSignals,
}

/// Host-side FPS / 3D Relative Mouse automatic mode detector (doc `03` §2.2.1).
///
/// Zero heap allocations.
#[derive(Debug, Clone, Copy)]
pub struct RelativeMouseHeuristic {
    mode: MousePointerMode,
    enter_hold_ms: u64,
    warp_latch_ms: u64,
    exit_grace_ms: u64,
    last_departure_ms: Option<u64>,
    warp_latched_until_ms: Option<u64>,
    trigger_since_ms: Option<u64>,
    exit_since_ms: Option<u64>,
}

impl Default for RelativeMouseHeuristic {
    fn default() -> Self {
        Self::new()
    }
}

impl RelativeMouseHeuristic {
    #[inline]
    pub const fn new() -> Self {
        Self {
            mode: MousePointerMode::Absolute,
            enter_hold_ms: RELATIVE_ENTER_HOLD_MS,
            warp_latch_ms: DEFAULT_WARP_LATCH_MS,
            exit_grace_ms: DEFAULT_RELATIVE_EXIT_GRACE_MS,
            last_departure_ms: None,
            warp_latched_until_ms: None,
            trigger_since_ms: None,
            exit_since_ms: None,
        }
    }

    /// Creates a heuristic detector with custom debounce timings (useful for tuned profiles).
    #[inline]
    pub const fn with_timings(enter_hold_ms: u64, warp_latch_ms: u64, exit_grace_ms: u64) -> Self {
        Self {
            mode: MousePointerMode::Absolute,
            enter_hold_ms,
            warp_latch_ms,
            exit_grace_ms,
            last_departure_ms: None,
            warp_latched_until_ms: None,
            trigger_since_ms: None,
            exit_since_ms: None,
        }
    }

    #[inline]
    pub const fn mode(&self) -> MousePointerMode {
        self.mode
    }

    /// Immediately exits `Relative` mode back to `Absolute` (e.g. Escape Chord or session reset).
    #[inline]
    pub fn force_exit(&mut self) {
        self.mode = MousePointerMode::Absolute;
        self.last_departure_ms = None;
        self.warp_latched_until_ms = None;
        self.trigger_since_ms = None;
        self.exit_since_ms = None;
    }

    /// Evaluates one host observation sample and returns the resulting pointer mode.
    pub fn evaluate(&mut self, sample: RelativeHeuristicSample) -> HeuristicEvalResult {
        let now = sample.now_ms;
        let dx = i64::from(sample.cursor_pos.0) - i64::from(sample.window_center.0);
        let dy = i64::from(sample.cursor_pos.1) - i64::from(sample.window_center.1);
        let dist_sq = dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy));

        let departed = dist_sq > i64::from(WARP_DEPARTURE_MIN_PX) * i64::from(WARP_DEPARTURE_MIN_PX);
        let at_center = dx.abs() <= i64::from(WARP_CENTER_TOLERANCE_PX)
            && dy.abs() <= i64::from(WARP_CENTER_TOLERANCE_PX);

        if sample.had_remote_mouse_input && departed {
            self.last_departure_ms = Some(now);
        } else if !sample.had_remote_mouse_input && at_center {
            if let Some(dep_ms) = self.last_departure_ms {
                if now.saturating_sub(dep_ms) <= WARP_RETURN_WINDOW_MS {
                    self.warp_latched_until_ms = Some(now.saturating_add(self.warp_latch_ms));
                    self.last_departure_ms = None;
                }
            }
        }

        // Expire stale departure record past the 16ms return window.
        if let Some(dep_ms) = self.last_departure_ms {
            if now.saturating_sub(dep_ms) > WARP_RETURN_WINDOW_MS {
                self.last_departure_ms = None;
            }
        }

        let warp_active = match self.warp_latched_until_ms {
            Some(until) if now <= until => true,
            Some(_) => {
                self.warp_latched_until_ms = None;
                false
            }
            None => false,
        };

        let clip_locked = sample.clip_locked_to_window
            || sample
                .clip_rect_size
                .is_some_and(|(w, h)| w <= CLIP_RECT_LOCK_MAX_PX && h <= CLIP_RECT_LOCK_MAX_PX);

        let signals = RelativeSignals {
            cursor_hidden: !sample.cursor_visible,
            clip_locked,
            warp_to_center: warp_active,
        };

        let prev_mode = self.mode;

        match self.mode {
            MousePointerMode::Absolute => {
                self.exit_since_ms = None;
                if signals.meets_trigger() {
                    let start = *self.trigger_since_ms.get_or_insert(now);
                    if now.saturating_sub(start) >= self.enter_hold_ms {
                        self.mode = MousePointerMode::Relative;
                        self.trigger_since_ms = None;
                        debug!(now_ms = now, ?signals, "entered FPS Relative Mouse mode");
                    }
                } else {
                    self.trigger_since_ms = None;
                }
            }
            MousePointerMode::Relative => {
                self.trigger_since_ms = None;
                if sample.cursor_visible {
                    // Opening a game menu restores cursor visibility -> immediate release.
                    self.mode = MousePointerMode::Absolute;
                    self.exit_since_ms = None;
                    self.warp_latched_until_ms = None;
                    debug!(now_ms = now, "exited Relative Mouse mode (cursor visible)");
                } else if !signals.meets_trigger() {
                    let start = *self.exit_since_ms.get_or_insert(now);
                    if now.saturating_sub(start) >= self.exit_grace_ms {
                        self.mode = MousePointerMode::Absolute;
                        self.exit_since_ms = None;
                        debug!(
                            now_ms = now,
                            "exited Relative Mouse mode (signals cleared past grace)"
                        );
                    }
                } else {
                    self.exit_since_ms = None;
                }
            }
        }

        HeuristicEvalResult {
            mode: self.mode,
            transitioned: self.mode != prev_mode,
            signals,
        }
    }
}

/// Output state of `EscapeChordDetector::update`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeChordState {
    /// Chord is not currently held.
    Idle,
    /// `Ctrl + Alt + Shift` is being held (`elapsed_ms < hold_ms`).
    Holding { elapsed_ms: u64 },
    /// Chord reached `>= 800 ms` hold threshold on this update (fires once per press).
    Triggered,
    /// Already fired for the current press; waiting for user to release the chord.
    LatchedUntilRelease,
}

/// Detects the local non-passthrough Escape Chord: holding `Ctrl + Alt + Shift` for `>= 800 ms`
/// (doc `03` §2.4.4).
#[derive(Debug, Clone, Copy)]
pub struct EscapeChordDetector {
    hold_threshold_ms: u64,
    held_since_ms: Option<u64>,
    latched: bool,
}

impl Default for EscapeChordDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl EscapeChordDetector {
    #[inline]
    pub const fn new() -> Self {
        Self {
            hold_threshold_ms: ESCAPE_CHORD_HOLD_MS,
            held_since_ms: None,
            latched: false,
        }
    }

    #[inline]
    pub const fn with_threshold_ms(hold_threshold_ms: u64) -> Self {
        Self {
            hold_threshold_ms,
            held_since_ms: None,
            latched: false,
        }
    }

    #[inline]
    pub fn reset(&mut self) {
        self.held_since_ms = None;
        self.latched = false;
    }

    /// Returns `true` iff at least one Ctrl, one Alt, and one Shift are held, with no extraneous non-chord keys.
    #[inline]
    fn is_pure_escape_chord(pressed: &PressedKeysBitset) -> bool {
        let ctrl =
            pressed.is_pressed(hid::LEFT_CONTROL.0) || pressed.is_pressed(hid::RIGHT_CONTROL.0);
        let alt = pressed.is_pressed(hid::LEFT_ALT.0) || pressed.is_pressed(hid::RIGHT_ALT.0);
        let shift =
            pressed.is_pressed(hid::LEFT_SHIFT.0) || pressed.is_pressed(hid::RIGHT_SHIFT.0);
        if !(ctrl && alt && shift) {
            return false;
        }
        // Reject if any non-Ctrl/Alt/Shift key is simultaneously pressed (e.g. Ctrl+Alt+Shift+S).
        const ALLOWED_WORD3: u64 = (1u64 << (hid::LEFT_CONTROL.0 & 63))
            | (1u64 << (hid::LEFT_SHIFT.0 & 63))
            | (1u64 << (hid::LEFT_ALT.0 & 63))
            | (1u64 << (hid::RIGHT_CONTROL.0 & 63))
            | (1u64 << (hid::RIGHT_SHIFT.0 & 63))
            | (1u64 << (hid::RIGHT_ALT.0 & 63));
        pressed.words[0] == 0
            && pressed.words[1] == 0
            && pressed.words[2] == 0
            && (pressed.words[3] & !ALLOWED_WORD3) == 0
    }

    /// Evaluates the current pressed-keys bitset at timestamp `now_ms`.
    pub fn update(&mut self, pressed: &PressedKeysBitset, now_ms: u64) -> EscapeChordState {
        if !Self::is_pure_escape_chord(pressed) {
            self.held_since_ms = None;
            self.latched = false;
            return EscapeChordState::Idle;
        }

        if self.latched {
            return EscapeChordState::LatchedUntilRelease;
        }

        let start = *self.held_since_ms.get_or_insert(now_ms);
        let elapsed_ms = now_ms.saturating_sub(start);
        if elapsed_ms >= self.hold_threshold_ms {
            self.latched = true;
            debug!(
                now_ms,
                elapsed_ms, "Escape Chord (Ctrl+Alt+Shift) triggered"
            );
            EscapeChordState::Triggered
        } else {
            EscapeChordState::Holding { elapsed_ms }
        }
    }
}

/// Client-side mouse delta coalescing cadence (doc `03` §2.5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseCoalesceRate {
    /// LAN direct passthrough (no coalescing delay).
    Passthrough,
    /// `250 Hz` (`4 ms` coalescing window) for responsive WAN P2P gaming.
    Hz250,
    /// `125 Hz` (`8 ms` coalescing window) for high-PPS-sensitive WAN/cellular links.
    Hz125,
}

impl MouseCoalesceRate {
    #[inline]
    pub const fn interval_us(self) -> u64 {
        match self {
            Self::Passthrough => 0,
            Self::Hz250 => COALESCE_INTERVAL_250HZ_US,
            Self::Hz125 => COALESCE_INTERVAL_125HZ_US,
        }
    }
}

/// Client-side lossless `(sum_dx, sum_dy)` accumulator for WAN P2P `125 Hz` / `250 Hz` mouse delta coalescing.
///
/// Guarantees exact total displacement preservation even across `i16` saturation boundaries.
#[derive(Debug, Clone, Copy)]
pub struct MouseDeltaCoalescer {
    rate: MouseCoalesceRate,
    acc_dx: i32,
    acc_dy: i32,
    last_emit_us: Option<u64>,
}

impl MouseDeltaCoalescer {
    #[inline]
    pub const fn new(rate: MouseCoalesceRate) -> Self {
        Self {
            rate,
            acc_dx: 0,
            acc_dy: 0,
            last_emit_us: None,
        }
    }

    #[inline]
    pub const fn rate(&self) -> MouseCoalesceRate {
        self.rate
    }

    #[inline]
    pub fn set_rate(&mut self, rate: MouseCoalesceRate) {
        self.rate = rate;
    }

    #[inline]
    pub const fn pending(&self) -> (i32, i32) {
        (self.acc_dx, self.acc_dy)
    }

    #[inline]
    pub const fn has_pending(&self) -> bool {
        self.acc_dx != 0 || self.acc_dy != 0
    }

    #[inline]
    pub fn reset(&mut self) {
        self.acc_dx = 0;
        self.acc_dy = 0;
        self.last_emit_us = None;
    }

    /// Pops one `i16`-bounded chunk from the internal accumulator without losing remainder.
    #[inline]
    fn pop_chunk(&mut self, now_us: u64) -> Option<(i16, i16)> {
        if self.acc_dx == 0 && self.acc_dy == 0 {
            return None;
        }
        let emit_dx = self.acc_dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let emit_dy = self.acc_dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        self.acc_dx -= i32::from(emit_dx);
        self.acc_dy -= i32::from(emit_dy);
        self.last_emit_us = Some(now_us);
        Some((emit_dx, emit_dy))
    }

    /// Accumulates a raw hardware delta `(dx, dy)` at timestamp `now_us`.
    /// Returns `Some((sum_dx, sum_dy))` when the coalescing cadence is due.
    #[inline]
    pub fn push_delta(&mut self, dx: i16, dy: i16, now_us: u64) -> Option<(i16, i16)> {
        self.acc_dx = self.acc_dx.saturating_add(i32::from(dx));
        self.acc_dy = self.acc_dy.saturating_add(i32::from(dy));

        let interval = self.rate.interval_us();
        if interval == 0 {
            return self.pop_chunk(now_us);
        }

        match self.last_emit_us {
            None => {
                // Start coalescing window on the first sample after idle; flush when cadence elapses.
                self.last_emit_us = Some(now_us);
                None
            }
            Some(prev) if now_us.saturating_sub(prev) >= interval => self.pop_chunk(now_us),
            Some(_) => None,
        }
    }

    /// Checks whether the cadence interval has elapsed and flushes accumulated deltas if non-zero.
    #[inline]
    pub fn poll_flush(&mut self, now_us: u64) -> Option<(i16, i16)> {
        if !self.has_pending() {
            return None;
        }
        let interval = self.rate.interval_us();
        let due = match self.last_emit_us {
            None => true,
            Some(prev) => now_us.saturating_sub(prev) >= interval,
        };
        if due {
            self.pop_chunk(now_us)
        } else {
            None
        }
    }

    /// Force-flushes one chunk regardless of cadence (e.g. before urgent mouse click / flush).
    #[inline]
    pub fn force_flush(&mut self, now_us: u64) -> Option<(i16, i16)> {
        self.pop_chunk(now_us)
    }
}

/// Host-side micro-step arrival jitter smoother for WAN mouse packet bunching (doc `03` §2.5.2).
///
/// When 2..3 mouse delta packets arrive in the same `<= 1.5 ms` burst due to WAN jitter,
/// spreads their combined displacement across `2..=4 ms` micro-steps using integer-exact
/// remainder-preserving division so `sum(emitted) == sum(ingested)` with zero precision loss.
#[derive(Debug, Clone, Copy)]
pub struct ArrivalJitterSmoother {
    step_interval_us: u64,
    bunch_threshold_us: u64,
    min_spread_steps: u8,
    max_spread_steps: u8,
    pending_dx: i32,
    pending_dy: i32,
    remaining_steps: u8,
    is_smoothing: bool,
    last_arrival_us: Option<u64>,
    last_step_us: Option<u64>,
}

impl Default for ArrivalJitterSmoother {
    fn default() -> Self {
        Self::new()
    }
}

impl ArrivalJitterSmoother {
    /// Creates a smoother with default `1 ms` micro-steps spreading bunched packets over `2..=4 ms`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            step_interval_us: DEFAULT_SMOOTHER_STEP_INTERVAL_US,
            bunch_threshold_us: DEFAULT_BUNCH_THRESHOLD_US,
            min_spread_steps: 2,
            max_spread_steps: 4,
            pending_dx: 0,
            pending_dy: 0,
            remaining_steps: 0,
            is_smoothing: false,
            last_arrival_us: None,
            last_step_us: None,
        }
    }

    /// Creates a smoother with custom micro-step interval (us) and spread step bounds (`1..=4`).
    #[inline]
    pub const fn with_config(
        step_interval_us: u64,
        bunch_threshold_us: u64,
        min_spread_steps: u8,
        max_spread_steps: u8,
    ) -> Self {
        let min_s = if min_spread_steps == 0 {
            1
        } else if min_spread_steps > 4 {
            4
        } else {
            min_spread_steps
        };
        let max_s = if max_spread_steps < min_s {
            min_s
        } else if max_spread_steps > 4 {
            4
        } else {
            max_spread_steps
        };
        Self {
            step_interval_us: if step_interval_us == 0 {
                1_000
            } else {
                step_interval_us
            },
            bunch_threshold_us,
            min_spread_steps: min_s,
            max_spread_steps: max_s,
            pending_dx: 0,
            pending_dy: 0,
            remaining_steps: 0,
            is_smoothing: false,
            last_arrival_us: None,
            last_step_us: None,
        }
    }

    #[inline]
    pub const fn pending(&self) -> (i32, i32) {
        (self.pending_dx, self.pending_dy)
    }

    #[inline]
    pub const fn remaining_steps(&self) -> u8 {
        self.remaining_steps
    }

    #[inline]
    pub fn reset(&mut self) {
        self.pending_dx = 0;
        self.pending_dy = 0;
        self.remaining_steps = 0;
        self.is_smoothing = false;
        self.last_arrival_us = None;
        self.last_step_us = None;
    }

    /// Ingests an incoming mouse delta packet at `now_us`.
    ///
    /// If the packet arrives isolated (not bunched and queue is empty), it is scheduled as a
    /// 1-step immediate injection; if it arrives bunched behind a recent packet, it spreads
    /// evenly across `min_spread_steps..=max_spread_steps` micro-steps.
    pub fn ingest(&mut self, dx: i16, dy: i16, now_us: u64) {
        if dx == 0 && dy == 0 {
            self.last_arrival_us = Some(now_us);
            return;
        }

        let bunched = self.remaining_steps > 0
            || self
                .last_arrival_us
                .is_some_and(|prev| now_us.saturating_sub(prev) <= self.bunch_threshold_us);

        self.pending_dx = self.pending_dx.saturating_add(i32::from(dx));
        self.pending_dy = self.pending_dy.saturating_add(i32::from(dy));
        self.last_arrival_us = Some(now_us);

        if bunched {
            let next_steps = self
                .remaining_steps
                .saturating_add(1)
                .clamp(self.min_spread_steps, self.max_spread_steps);
            self.remaining_steps = next_steps;
            self.is_smoothing = true;
        } else {
            self.remaining_steps = 1;
            self.is_smoothing = false;
        }
    }

    /// Advances the smoother at `now_us`, emitting the next integer-exact micro-step if due.
    pub fn tick(&mut self, now_us: u64) -> Option<(i16, i16)> {
        if self.pending_dx == 0 && self.pending_dy == 0 {
            self.remaining_steps = 0;
            self.is_smoothing = false;
            return None;
        }

        let steps = self.remaining_steps.max(1);
        if self.is_smoothing {
            if let Some(prev_step) = self.last_step_us {
                if now_us.saturating_sub(prev_step) < self.step_interval_us {
                    return None;
                }
            }
        }

        let (step_dx, step_dy) = if steps == 1 {
            (
                self.pending_dx
                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
                self.pending_dy
                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            )
        } else {
            let denom = i32::from(steps);
            // Integer division towards zero; final step emits exact accumulated remainder.
            let qx = (self.pending_dx / denom).clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                as i16;
            let qy = (self.pending_dy / denom).clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                as i16;
            (qx, qy)
        };

        self.pending_dx -= i32::from(step_dx);
        self.pending_dy -= i32::from(step_dy);
        self.remaining_steps = steps - 1;
        if self.pending_dx == 0 && self.pending_dy == 0 {
            self.remaining_steps = 0;
            self.is_smoothing = false;
        } else if self.remaining_steps == 0 {
            // Preserve any overflow remainder across another step.
            self.remaining_steps = 1;
        }
        self.last_step_us = Some(now_us);

        if step_dx == 0 && step_dy == 0 {
            // Sub-unit integer step (e.g. total delta 1 across 2 steps): emit remainder on next step.
            None
        } else {
            Some((step_dx, step_dy))
        }
    }
}
