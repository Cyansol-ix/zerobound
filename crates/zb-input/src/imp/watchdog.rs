use crate::contract::{
    DiscreteInputEvent, GamepadState, HidKeyCode, InputEvent, InputInjector, InputWatchdogPolicy,
    PressedKeysBitset, MAX_GAMEPAD_SLOTS,
};
use crate::imp::redundancy::DiscreteEventKind;
use zb_proto::PathState;

/// Timeout (ms) after which an inactive virtual gamepad slot is unplugged in `PathState::Active`
/// (per technical spec `03` §3.2).
pub const GAMEPAD_DISCONNECT_TIMEOUT_MS: u64 = 2_000;

/// Summary of emergency release actions emitted by `InputWatchdog`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReleaseSummary {
    pub keys_released: u16,
    pub mouse_buttons_released: u8,
    pub gamepads_neutralized: u8,
}

/// Summary of state reconciliation emitted when a client reconnects / recovers from migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReconcileSummary {
    pub keys_released: u16,
    pub keys_pressed: u16,
    pub mouse_buttons_released: u8,
    pub mouse_buttons_pressed: u8,
}

/// Outcome returned by `InputWatchdog::tick`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogAction {
    /// No keys/buttons/gamepad axes are currently held; nothing to guard.
    Idle,
    /// Link is healthy within the active timeout threshold.
    ActiveHealthy,
    /// Link is migrating (`PathMigrating` / `RelayToP2pUpgrade`); held state is frozen
    /// within the `MIGRATION_HOLD_MS` (600ms) protection window.
    MigrationHolding { elapsed_ms: u64 },
    /// `STUCK_KEY_TIMEOUT_MS` (300ms) expired in `PathState::Active`; all held inputs released.
    ActiveTimeoutReleased(ReleaseSummary),
    /// `MIGRATION_HOLD_MS` (600ms) expired without path recovery; all held inputs released.
    MigrationTimeoutReleased(ReleaseSummary),
}

#[inline]
fn is_gamepad_non_neutral(gp: &GamepadState) -> bool {
    let buttons = gp.buttons;
    let lt = gp.left_trigger;
    let rt = gp.right_trigger;
    let lx = gp.left_stick_x;
    let ly = gp.left_stick_y;
    let rx = gp.right_stick_x;
    let ry = gp.right_stick_y;
    buttons != 0 || lt != 0 || rt != 0 || lx != 0 || ly != 0 || rx != 0 || ry != 0
}

#[inline]
fn neutralize_gamepad(gp: &GamepadState) -> GamepadState {
    let seq = gp.report_seq;
    GamepadState {
        slot_index: gp.slot_index,
        profile_hint: gp.profile_hint,
        buttons: 0,
        left_trigger: 0,
        right_trigger: 0,
        left_stick_x: 0,
        left_stick_y: 0,
        right_stick_x: 0,
        right_stick_y: 0,
        report_seq: seq.wrapping_add(1),
        battery_level: gp.battery_level,
        flags: gp.flags,
    }
}

/// Host-side path-aware anti-stuck-key watchdog (`300ms` Active / `600ms` Migration Hold).
///
/// Tracks the currently held keyboard `PressedKeysBitset`, `mouse_btn_mask`, and
/// `active_gamepads` with zero heap allocation.
#[derive(Debug, Clone)]
pub struct InputWatchdog {
    pressed_keys: PressedKeysBitset,
    mouse_btn_mask: u8,
    active_gamepads: [Option<GamepadState>; MAX_GAMEPAD_SLOTS as usize],
    gamepad_last_seen_ms: [u64; MAX_GAMEPAD_SLOTS as usize],
    policy: InputWatchdogPolicy,
    last_input_time_ms: u64,
    migration_started_ms: Option<u64>,
}

impl Default for InputWatchdog {
    fn default() -> Self {
        Self::new(InputWatchdogPolicy::default(), 0)
    }
}

impl InputWatchdog {
    #[inline]
    pub const fn new(policy: InputWatchdogPolicy, now_ms: u64) -> Self {
        let migration_started_ms = match policy.path_state {
            PathState::PathMigrating | PathState::RelayToP2pUpgrade => Some(now_ms),
            PathState::Active => None,
        };
        Self {
            pressed_keys: PressedKeysBitset::new(),
            mouse_btn_mask: 0,
            active_gamepads: [None; MAX_GAMEPAD_SLOTS as usize],
            gamepad_last_seen_ms: [0; MAX_GAMEPAD_SLOTS as usize],
            policy,
            last_input_time_ms: now_ms,
            migration_started_ms,
        }
    }

    #[inline]
    pub const fn pressed_keys(&self) -> &PressedKeysBitset {
        &self.pressed_keys
    }

    #[inline]
    pub const fn mouse_btn_mask(&self) -> u8 {
        self.mouse_btn_mask
    }

    #[inline]
    pub const fn active_gamepads(&self) -> &[Option<GamepadState>; MAX_GAMEPAD_SLOTS as usize] {
        &self.active_gamepads
    }

    #[inline]
    pub const fn policy(&self) -> InputWatchdogPolicy {
        self.policy
    }

    #[inline]
    pub const fn last_input_time_ms(&self) -> u64 {
        self.last_input_time_ms
    }

    #[inline]
    pub fn set_policy(&mut self, policy: InputWatchdogPolicy, now_ms: u64) {
        let was_migrating = self.is_migrating();
        self.policy = policy;
        let now_migrating = self.is_migrating();
        if !was_migrating && now_migrating {
            self.migration_started_ms = Some(now_ms);
        } else if !now_migrating {
            self.migration_started_ms = None;
        }
    }

    /// Updates the transport path state (`Active`, `PathMigrating`, or `RelayToP2pUpgrade`).
    #[inline]
    pub fn set_path_state(&mut self, path_state: PathState, now_ms: u64) {
        let was_migrating = self.is_migrating();
        self.policy.path_state = path_state;
        let now_migrating = self.is_migrating();
        if !was_migrating && now_migrating {
            self.migration_started_ms = Some(now_ms);
        } else if !now_migrating {
            self.migration_started_ms = None;
        }
    }

    #[inline]
    pub const fn is_migrating(&self) -> bool {
        matches!(
            self.policy.path_state,
            PathState::PathMigrating | PathState::RelayToP2pUpgrade
        )
    }

    /// Returns `true` if any keyboard key, mouse button, or gamepad axis/button is currently held.
    pub fn has_held_input(&self) -> bool {
        if self.pressed_keys.any_pressed() || self.mouse_btn_mask != 0 {
            return true;
        }
        for gp in self.active_gamepads.iter().flatten() {
            if is_gamepad_non_neutral(gp) {
                return true;
            }
        }
        false
    }

    /// Records a keyboard press/release applied to the Host and refreshes the liveness timestamp.
    #[inline]
    pub fn on_key_event(&mut self, hid: HidKeyCode, pressed: bool, now_ms: u64) {
        self.pressed_keys.set(hid.0, pressed);
        self.last_input_time_ms = now_ms;
    }

    /// Records a mouse button press/release applied to the Host and refreshes liveness.
    #[inline]
    pub fn on_mouse_button(&mut self, button: u8, pressed: bool, now_ms: u64) {
        if button < 8 {
            let bit = 1u8 << button;
            if pressed {
                self.mouse_btn_mask |= bit;
            } else {
                self.mouse_btn_mask &= !bit;
            }
        }
        self.last_input_time_ms = now_ms;
    }

    /// Records non-discrete input activity (e.g. mouse motion/wheel) to refresh liveness.
    #[inline]
    pub fn on_input_activity(&mut self, now_ms: u64) {
        self.last_input_time_ms = now_ms;
    }

    /// Records an incoming `DiscreteInputEvent` decoded by `InputRedundancyReceiver`.
    #[inline]
    pub fn on_discrete_event(&mut self, ev: &DiscreteInputEvent, now_ms: u64) {
        match DiscreteEventKind::from_u8(ev.kind) {
            Some(DiscreteEventKind::KeyDown) => {
                self.on_key_event(HidKeyCode(ev.code), true, now_ms)
            }
            Some(DiscreteEventKind::KeyUp) => {
                self.on_key_event(HidKeyCode(ev.code), false, now_ms)
            }
            Some(DiscreteEventKind::MouseBtnDown) => self.on_mouse_button(ev.code, true, now_ms),
            Some(DiscreteEventKind::MouseBtnUp) => self.on_mouse_button(ev.code, false, now_ms),
            Some(DiscreteEventKind::Wheel) => self.on_input_activity(now_ms),
            None => {}
        }
    }

    /// Records an incoming `GamepadState` snapshot for a valid slot (`0..MAX_GAMEPAD_SLOTS`).
    pub fn on_gamepad_state(&mut self, state: GamepadState, now_ms: u64) {
        let slot = state.slot_index as usize;
        if slot >= MAX_GAMEPAD_SLOTS as usize {
            return;
        }
        // Reject stale out-of-order reports when slot is already populated.
        if let Some(prev) = self.active_gamepads[slot] {
            let prev_seq = prev.report_seq;
            let new_seq = state.report_seq;
            if (new_seq.wrapping_sub(prev_seq) as i32) < 0 {
                return;
            }
        }
        self.active_gamepads[slot] = Some(state);
        self.gamepad_last_seen_ms[slot] = now_ms;
        self.last_input_time_ms = now_ms;
    }

    /// Refreshes liveness from a periodic `InputKeepAlive` frame (`80ms` cadence) and
    /// reconciles any bitset/button drift against the client's authoritative snapshot.
    pub fn on_keepalive(
        &mut self,
        now_ms: u64,
        remote_keys: &PressedKeysBitset,
        remote_mouse_mask: u8,
        injector: &dyn InputInjector,
    ) -> ReconcileSummary {
        self.last_input_time_ms = now_ms;
        self.reconcile_internal(remote_keys, remote_mouse_mask, injector)
    }

    /// Called when 0-RTT path migration or Relay-to-P2P upgrade completes within
    /// `MIGRATION_HOLD_MS` (600ms). Transitions back to `PathState::Active`, refreshes
    /// liveness, and applies the exact diff between frozen Host state and the client's
    /// post-migration `PressedKeysBitset` + `mouse_btn_mask`.
    pub fn on_migration_recovered(
        &mut self,
        now_ms: u64,
        remote_keys: &PressedKeysBitset,
        remote_mouse_mask: u8,
        injector: &dyn InputInjector,
    ) -> ReconcileSummary {
        self.policy.path_state = PathState::Active;
        self.migration_started_ms = None;
        self.last_input_time_ms = now_ms;
        self.reconcile_internal(remote_keys, remote_mouse_mask, injector)
    }

    /// Evaluates the path-aware watchdog timeout at `now_ms`.
    ///
    /// - In `PathState::Active`: fires emergency release when `elapsed >= active_timeout_ms` (300ms).
    /// - In `PathState::PathMigrating` / `RelayToP2pUpgrade`: freezes held keyboard/mouse/gamepad
    ///   state while `elapsed < migration_hold_ms` (600ms), and fires full emergency release once
    ///   `elapsed >= migration_hold_ms`.
    pub fn tick(&mut self, now_ms: u64, injector: &dyn InputInjector) -> WatchdogAction {
        if !self.has_held_input() {
            if self.is_migrating() {
                let migration_ref_ms = self.migration_started_ms.unwrap_or(self.last_input_time_ms);
                if now_ms.saturating_sub(migration_ref_ms) >= self.policy.migration_hold_ms {
                    self.policy.path_state = PathState::Active;
                    self.migration_started_ms = None;
                }
            }
            return WatchdogAction::Idle;
        }

        let elapsed_ms = now_ms.saturating_sub(self.last_input_time_ms);

        match self.policy.path_state {
            PathState::Active => {
                if elapsed_ms >= self.policy.active_timeout_ms {
                    let summary = self.execute_emergency_release(injector);
                    WatchdogAction::ActiveTimeoutReleased(summary)
                } else {
                    WatchdogAction::ActiveHealthy
                }
            }
            PathState::PathMigrating | PathState::RelayToP2pUpgrade => {
                if elapsed_ms >= self.policy.migration_hold_ms {
                    let summary = self.execute_emergency_release(injector);
                    self.policy.path_state = PathState::Active;
                    self.migration_started_ms = None;
                    WatchdogAction::MigrationTimeoutReleased(summary)
                } else {
                    WatchdogAction::MigrationHolding { elapsed_ms }
                }
            }
        }
    }

    /// Immediately releases all currently held keyboard keys (in reverse bitset order),
    /// mouse buttons, and active gamepad inputs, invokes `injector.release_all_keys()`,
    /// and clears tracked state.
    pub fn force_release_all(&mut self, injector: &dyn InputInjector) -> ReleaseSummary {
        self.execute_emergency_release(injector)
    }

    /// Unplugs virtual gamepad slots that have been silent beyond `GAMEPAD_DISCONNECT_TIMEOUT_MS`
    /// (`2000ms`), pausing removal while a path migration hold window is active.
    pub fn cleanup_stale_gamepads(
        &mut self,
        now_ms: u64,
        injector: &mut dyn InputInjector,
    ) -> u8 {
        if self.is_migrating() {
            return 0;
        }
        let mut removed = 0u8;
        for slot in 0..MAX_GAMEPAD_SLOTS as usize {
            if self.active_gamepads[slot].is_some()
                && now_ms.saturating_sub(self.gamepad_last_seen_ms[slot])
                    > GAMEPAD_DISCONNECT_TIMEOUT_MS
            {
                let _ = injector.remove_virtual_gamepad(slot as u8);
                self.active_gamepads[slot] = None;
                removed += 1;
            }
        }
        removed
    }

    fn execute_emergency_release(&mut self, injector: &dyn InputInjector) -> ReleaseSummary {
        let mut summary = ReleaseSummary::default();

        // 1. Emit KeyUp for every set bit in `pressed_keys` in reverse HID order (255 -> 0).
        for word_idx in (0..4usize).rev() {
            let mut word = self.pressed_keys.words[word_idx];
            while word != 0 {
                let bit = 63 - word.leading_zeros() as usize;
                let hid = ((word_idx << 6) | bit) as u8;
                let _ = injector.inject(InputEvent::Key {
                    hid: HidKeyCode(hid),
                    pressed: false,
                    modifiers: 0,
                });
                summary.keys_released += 1;
                word &= !(1u64 << bit);
            }
        }

        // 2. Emit MouseUp for every pressed mouse button.
        for bit in (0..8u8).rev() {
            if (self.mouse_btn_mask & (1u8 << bit)) != 0 {
                let _ = injector.inject(InputEvent::MouseButton {
                    button: bit,
                    pressed: false,
                });
                summary.mouse_buttons_released += 1;
            }
        }

        // 3. Neutralize any active gamepad holding non-zero buttons/triggers/sticks.
        for slot in &mut self.active_gamepads {
            if let Some(gp) = *slot {
                if is_gamepad_non_neutral(&gp) {
                    let neutral = neutralize_gamepad(&gp);
                    let _ = injector.inject(InputEvent::Gamepad(neutral));
                    *slot = Some(neutral);
                    summary.gamepads_neutralized += 1;
                }
            }
        }

        // 4. Invoke backend-level hard safety sweep and clear Host bitsets.
        injector.release_all_keys();
        self.pressed_keys.clear();
        self.mouse_btn_mask = 0;

        summary
    }

    fn reconcile_internal(
        &mut self,
        remote_keys: &PressedKeysBitset,
        remote_mouse_mask: u8,
        injector: &dyn InputInjector,
    ) -> ReconcileSummary {
        let mut summary = ReconcileSummary::default();

        // Release keys held on Host (`1`) that are no longer pressed on Client (`0`) in reverse order.
        for word_idx in (0..4usize).rev() {
            let mut to_release = self.pressed_keys.words[word_idx] & !remote_keys.words[word_idx];
            while to_release != 0 {
                let bit = 63 - to_release.leading_zeros() as usize;
                let hid = ((word_idx << 6) | bit) as u8;
                let _ = injector.inject(InputEvent::Key {
                    hid: HidKeyCode(hid),
                    pressed: false,
                    modifiers: 0,
                });
                summary.keys_released += 1;
                to_release &= !(1u64 << bit);
            }
        }

        // Press keys not held on Host (`0`) that became pressed on Client (`1`) during migration.
        for word_idx in 0..4usize {
            let mut to_press = !self.pressed_keys.words[word_idx] & remote_keys.words[word_idx];
            while to_press != 0 {
                let bit = to_press.trailing_zeros() as usize;
                let hid = ((word_idx << 6) | bit) as u8;
                let _ = injector.inject(InputEvent::Key {
                    hid: HidKeyCode(hid),
                    pressed: true,
                    modifiers: 0,
                });
                summary.keys_pressed += 1;
                to_press &= to_press - 1;
            }
        }

        // Reconcile mouse buttons released during migration.
        let mouse_to_release = self.mouse_btn_mask & !remote_mouse_mask;
        for bit in (0..8u8).rev() {
            if (mouse_to_release & (1u8 << bit)) != 0 {
                let _ = injector.inject(InputEvent::MouseButton {
                    button: bit,
                    pressed: false,
                });
                summary.mouse_buttons_released += 1;
            }
        }

        // Reconcile mouse buttons pressed during migration.
        let mouse_to_press = !self.mouse_btn_mask & remote_mouse_mask;
        for bit in 0..8u8 {
            if (mouse_to_press & (1u8 << bit)) != 0 {
                let _ = injector.inject(InputEvent::MouseButton {
                    button: bit,
                    pressed: true,
                });
                summary.mouse_buttons_pressed += 1;
            }
        }

        self.pressed_keys = *remote_keys;
        self.mouse_btn_mask = remote_mouse_mask;
        summary
    }
}
