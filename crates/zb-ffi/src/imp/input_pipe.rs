//! Lock-free SPSC high-frequency input pipeline (`ZbInputEvent` -> `0x03` wire frames).
//!
//! Design invariants:
//! - Each session owns a fixed-capacity `zb_proto::SpscRingBuffer<ZbInputEvent, 512>` split via
//!   `split_owned()` into a producer handle and consumer handle.
//! - Producer <-> Consumer synchronization is strictly lock-free (`Acquire`/`Release` atomics on
//!   separate 64-byte cache lines); ZERO `Mutex` contention between UI/input thread and network TX.
//! - Hot path (`try_push`, `drain_into_entries`, `encode_input_payload`) performs ZERO dynamic
//!   heap allocations.
//! - Integrates `zb_input` client-side state: `PressedKeysBitset` (for deterministic
//!   `release_all_keys()` anti-stuck-key reset on disconnect/focus-loss), `CursorShapeCache`,
//!   `RelativeMouseHeuristic`, `TouchArbitrator`, and optional `HudRuntimeEngine`.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;
use zb_input::{
    CursorShapeCache, GamepadState, HidKeyCode, HudLayoutProfile, HudRuntimeEngine,
    HudValidationError, InputEvent, PressedKeysBitset, RelativeMouseHeuristic, TouchAction,
    TouchArbitrator, TouchArbitratorConfig, TouchInteractionMode, TouchPointerEvent,
    TouchSurfaceSpec,
};
use zb_proto::{
    write_input_packet, InputEventEntry, InputPacketHeader, OwnedSpscConsumer, OwnedSpscProducer,
    ProtoError, SpscRingBuffer,
};

use crate::contract::{FfiError, ZbInputEvent};

/// Fixed SPSC ring buffer capacity per session (power-of-two, fits >500ms of 1000Hz polling).
pub const INPUT_SPSC_CAPACITY: usize = 512;

/// Maximum number of `InputEventEntry` items packed into a single `0x03` UDP datagram
/// (`16B header + 16 * 16B entries = 272B`, well below 1200B initial MTU).
pub const MAX_INPUT_BATCH_ENTRIES: usize = 16;

/// `InputEventEntry::ev_type` wire discriminants on Channel `0x03`.
pub const INPUT_EV_MOUSE_ABS: u8 = 0x01;
pub const INPUT_EV_MOUSE_REL: u8 = 0x02;
pub const INPUT_EV_MOUSE_BTN: u8 = 0x03;
pub const INPUT_EV_MOUSE_WHEEL: u8 = 0x04;
pub const INPUT_EV_KEY: u8 = 0x05;
pub const INPUT_EV_GAMEPAD: u8 = 0x06;
/// Explicit anti-stuck-key release-all reset frame sent on disconnect or focus loss.
pub const INPUT_EV_RELEASE_ALL: u8 = 0xFF;

/// `InputPacketHeader::flags` bit indicating an anti-stuck-key `release_all_keys()` reset frame.
pub const INPUT_HEADER_FLAG_RELEASE_ALL: u8 = 0x01;

/// Atomic spin guard ensuring exclusive `&mut` access to the producer side of `SpscRingBuffer`
/// without any OS mutex syscall or heap allocation, while keeping Producer <-> Consumer 100%
/// lock-free.
struct ProducerGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> ProducerGuard<'a> {
    #[inline]
    fn acquire(flag: &'a AtomicBool) -> Self {
        while flag
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self { flag }
    }
}

impl Drop for ProducerGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Lock-free producer endpoint for a session's `0x03` realtime input ring buffer.
pub struct SessionInputProducer {
    producer_busy: AtomicBool,
    producer: UnsafeCell<OwnedSpscProducer<ZbInputEvent, INPUT_SPSC_CAPACITY>>,
    notify: Arc<Notify>,
    pushed_total: AtomicU64,
    dropped_full_total: AtomicU64,
    /// Atomic 256-bit mask tracking locally pressed HID keys so `release_all_keys()` can
    /// emit exact key-up events plus the `INPUT_EV_RELEASE_ALL` sentinel on disconnect.
    pressed_key_words: [AtomicU64; 4],
    /// Atomic bitmask of locally pressed mouse buttons (bits 0..=7).
    pressed_mouse_buttons: AtomicU32,
}

// SAFETY:
// `SessionInputProducer` is `Send + Sync` because:
// 1. `OwnedSpscProducer<ZbInputEvent, INPUT_SPSC_CAPACITY>` is `Send` (`ZbInputEvent: Copy + Send`).
// 2. Every mutable access to `self.producer` is strictly serialized by `self.producer_busy`
//    (`AtomicBool` Acquire/Release CAS), guaranteeing Rust's aliasing rule (`&mut` exclusivity).
// 3. All other fields are atomic primitives or `Arc<Notify>` (`Send + Sync`).
unsafe impl Send for SessionInputProducer {}
// SAFETY: See above — `producer_busy` enforces strict mutual exclusion for producer writes
// while the consumer thread independently owns `OwnedSpscConsumer`.
unsafe impl Sync for SessionInputProducer {}

/// Consumer endpoint owned exclusively by the session's `0x03` urgent UDP TX task.
pub struct SessionInputConsumer {
    consumer: OwnedSpscConsumer<ZbInputEvent, INPUT_SPSC_CAPACITY>,
    notify: Arc<Notify>,
    input_seq: u32,
    ack_cursor_hash: Arc<AtomicU16>,
    sent_events_total: Arc<AtomicU64>,
}

/// Creates a matched lock-free `(SessionInputProducer, SessionInputConsumer)` pair backed by
/// `zb_proto::SpscRingBuffer::<ZbInputEvent, INPUT_SPSC_CAPACITY>::new().split_owned()`.
pub fn create_session_input_pipe(
    ack_cursor_hash: Arc<AtomicU16>,
    sent_events_total: Arc<AtomicU64>,
) -> (Arc<SessionInputProducer>, SessionInputConsumer) {
    let ring = SpscRingBuffer::<ZbInputEvent, INPUT_SPSC_CAPACITY>::new();
    let (prod, cons) = ring.split_owned();
    let notify = Arc::new(Notify::new());

    let producer = Arc::new(SessionInputProducer {
        producer_busy: AtomicBool::new(false),
        producer: UnsafeCell::new(prod),
        notify: Arc::clone(&notify),
        pushed_total: AtomicU64::new(0),
        dropped_full_total: AtomicU64::new(0),
        pressed_key_words: [
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
        ],
        pressed_mouse_buttons: AtomicU32::new(0),
    });

    let consumer = SessionInputConsumer {
        consumer: cons,
        notify,
        input_seq: 0,
        ack_cursor_hash,
        sent_events_total,
    };

    (producer, consumer)
}

impl SessionInputProducer {
    /// Zero-copy, zero-allocation lock-free push of a `ZbInputEvent` into the SPSC ring buffer.
    ///
    /// Immediately wakes the `0x03` TX coroutine via `Notify::notify_one()`.
    /// Returns `Err(FfiError::InputQueueFull)` if all `INPUT_SPSC_CAPACITY` slots are occupied;
    /// on failure, local held-key / mouse-button bitsets are NOT mutated so anti-stuck-key
    /// `release_all_keys()` remains accurate.
    #[inline]
    pub fn try_push(&self, event: ZbInputEvent) -> Result<(), FfiError> {
        let pushed = {
            let _guard = ProducerGuard::acquire(&self.producer_busy);
            // SAFETY: `_guard` holds `self.producer_busy == true` with Acquire ordering,
            // guaranteeing exclusive mutable access to `OwnedSpscProducer` for this scope.
            let prod = unsafe { &mut *self.producer.get() };
            prod.try_push(event)
        };

        match pushed {
            Ok(()) => {
                self.track_pressed_state(event);
                self.pushed_total.fetch_add(1, Ordering::Relaxed);
                self.notify.notify_one();
                Ok(())
            }
            Err(_) => {
                self.dropped_full_total.fetch_add(1, Ordering::Relaxed);
                Err(FfiError::InputQueueFull)
            }
        }
    }

    /// Returns the fixed capacity of the underlying SPSC ring buffer.
    #[inline]
    pub const fn capacity(&self) -> usize {
        INPUT_SPSC_CAPACITY
    }

    /// Returns the approximate number of queued events currently awaiting TX.
    #[inline]
    pub fn pending_len(&self) -> usize {
        let _guard = ProducerGuard::acquire(&self.producer_busy);
        // SAFETY: `_guard` guarantees exclusive access while inspecting `OwnedSpscProducer::len()`.
        let prod = unsafe { &*self.producer.get() };
        prod.len()
    }

    /// Returns total events successfully pushed since session creation.
    #[inline]
    pub fn pushed_total(&self) -> u64 {
        self.pushed_total.load(Ordering::Relaxed)
    }

    /// Returns total events rejected due to `InputQueueFull`.
    #[inline]
    pub fn dropped_full_total(&self) -> u64 {
        self.dropped_full_total.load(Ordering::Relaxed)
    }

    /// Captures and clears the locally pressed keys bitset + mouse button mask for
    /// anti-stuck-key `release_all_keys()` emission on disconnect or focus loss.
    pub fn take_pressed_state_for_release(&self) -> (PressedKeysBitset, u8) {
        let mut bitset = PressedKeysBitset::new();
        for (i, word) in self.pressed_key_words.iter().enumerate() {
            bitset.words[i] = word.swap(0, Ordering::AcqRel);
        }
        let buttons = (self.pressed_mouse_buttons.swap(0, Ordering::AcqRel) & 0xFF) as u8;
        (bitset, buttons)
    }

    /// Returns a snapshot of currently held keys without clearing them.
    pub fn snapshot_pressed_keys(&self) -> PressedKeysBitset {
        let mut bitset = PressedKeysBitset::new();
        for (i, word) in self.pressed_key_words.iter().enumerate() {
            bitset.words[i] = word.load(Ordering::Acquire);
        }
        bitset
    }

    /// Wakes the consumer task directly (used on shutdown/release-all).
    #[inline]
    pub fn wake_consumer(&self) {
        self.notify.notify_one();
    }

    #[inline]
    fn track_pressed_state(&self, event: ZbInputEvent) {
        match event {
            ZbInputEvent::Key {
                hid_scancode,
                pressed,
                ..
            } => {
                let code = (hid_scancode & 0xFF) as u8;
                let word_idx = (code >> 6) as usize;
                let bit = 1u64 << (code & 63);
                if pressed {
                    self.pressed_key_words[word_idx].fetch_or(bit, Ordering::Relaxed);
                } else {
                    self.pressed_key_words[word_idx].fetch_and(!bit, Ordering::Relaxed);
                }
            }
            ZbInputEvent::MouseButton { button, pressed } => {
                if button < 8 {
                    let bit = 1u32 << button;
                    if pressed {
                        self.pressed_mouse_buttons.fetch_or(bit, Ordering::Relaxed);
                    } else {
                        self.pressed_mouse_buttons
                            .fetch_and(!bit, Ordering::Relaxed);
                    }
                }
            }
            ZbInputEvent::MouseAbs { .. }
            | ZbInputEvent::MouseRel { .. }
            | ZbInputEvent::MouseWheel { .. }
            | ZbInputEvent::Gamepad { .. } => {}
        }
    }
}

impl SessionInputConsumer {
    /// Returns a cloned handle to the wakeup `Notify` so async select loops can await producer
    /// wakeups without holding a shared reference to the `!Sync` `OwnedSpscConsumer` across
    /// `.await` boundaries.
    #[inline]
    pub fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    /// Returns `true` when at least one event is waiting in the SPSC queue.
    #[inline]
    pub fn has_pending(&self) -> bool {
        !self.consumer.is_empty()
    }

    /// Pops up to `out.len()` events in strict FIFO order without any heap allocation.
    #[inline]
    pub fn drain_batch(&mut self, out: &mut [ZbInputEvent]) -> usize {
        let mut count = 0usize;
        while count < out.len() {
            if let Some(ev) = self.consumer.try_pop() {
                out[count] = ev;
                count += 1;
            } else {
                break;
            }
        }
        count
    }

    /// Drains up to `MAX_INPUT_BATCH_ENTRIES` events from the SPSC queue and encodes them
    /// directly into `dst` as a `zb_proto` compact binary `0x03` packet payload.
    ///
    /// Returns `Ok(Some((bytes_written, event_count)))` if at least one event was drained,
    /// or `Ok(None)` if the ring buffer is empty.
    pub fn encode_next_batch(
        &mut self,
        client_ts_us: u64,
        dst: &mut [u8],
    ) -> Result<Option<(usize, usize)>, ProtoError> {
        let mut entries = [InputEventEntry {
            x_or_dx: 0,
            y_or_dy: 0,
            code_or_aux: 0,
            modifiers: 0,
            seq_delta: 0,
            ev_type: 0,
        }; MAX_INPUT_BATCH_ENTRIES];

        let mut count = 0usize;
        while count < MAX_INPUT_BATCH_ENTRIES {
            match self.consumer.try_pop() {
                Some(ev) => {
                    entries[count] = encode_zb_input_entry(ev, count as u8);
                    count += 1;
                }
                None => break,
            }
        }

        if count == 0 {
            return Ok(None);
        }

        self.input_seq = self.input_seq.wrapping_add(1);
        let hdr = InputPacketHeader {
            client_ts_us,
            input_seq: self.input_seq,
            ack_cursor_hash: self.ack_cursor_hash.load(Ordering::Acquire),
            event_count: count as u8,
            flags: 0,
        };

        let written = write_input_packet(&hdr, &entries[..count], dst)?;
        self.sent_events_total
            .fetch_add(count as u64, Ordering::Relaxed);
        Ok(Some((written, count)))
    }

    /// Encodes a deterministic anti-stuck-key `release_all_keys()` `0x03` packet payload directly
    /// into `dst` (includes explicit key-up entries for held keys + mouse buttons + the
    /// `INPUT_EV_RELEASE_ALL` sentinel with `INPUT_HEADER_FLAG_RELEASE_ALL` set).
    pub fn encode_release_all_packet(
        &mut self,
        client_ts_us: u64,
        held_keys: &PressedKeysBitset,
        held_mouse_buttons: u8,
        dst: &mut [u8],
    ) -> Result<usize, ProtoError> {
        let mut entries = [InputEventEntry {
            x_or_dx: 0,
            y_or_dy: 0,
            code_or_aux: 0,
            modifiers: 0,
            seq_delta: 0,
            ev_type: 0,
        }; MAX_INPUT_BATCH_ENTRIES];

        let mut count = 0usize;

        // Reserve the final slot for the explicit INPUT_EV_RELEASE_ALL sentinel.
        let max_individual = MAX_INPUT_BATCH_ENTRIES - 1;

        for hid in 0u8..=u8::MAX {
            if count >= max_individual {
                break;
            }
            if held_keys.is_pressed(hid) {
                entries[count] = encode_zb_input_entry(
                    ZbInputEvent::Key {
                        hid_scancode: u32::from(hid),
                        pressed: false,
                        modifiers: 0,
                    },
                    count as u8,
                );
                count += 1;
            }
        }

        for btn in 0u8..8u8 {
            if count >= max_individual {
                break;
            }
            if (held_mouse_buttons & (1u8 << btn)) != 0 {
                entries[count] = encode_zb_input_entry(
                    ZbInputEvent::MouseButton {
                        button: btn,
                        pressed: false,
                    },
                    count as u8,
                );
                count += 1;
            }
        }

        entries[count] = InputEventEntry {
            x_or_dx: 0,
            y_or_dy: 0,
            code_or_aux: 0,
            modifiers: 0,
            seq_delta: count as u8,
            ev_type: INPUT_EV_RELEASE_ALL,
        };
        count += 1;

        self.input_seq = self.input_seq.wrapping_add(1);
        let hdr = InputPacketHeader {
            client_ts_us,
            input_seq: self.input_seq,
            ack_cursor_hash: self.ack_cursor_hash.load(Ordering::Acquire),
            event_count: count as u8,
            flags: INPUT_HEADER_FLAG_RELEASE_ALL,
        };

        let written = write_input_packet(&hdr, &entries[..count], dst)?;
        self.sent_events_total
            .fetch_add(count as u64, Ordering::Relaxed);
        Ok(written)
    }
}

/// Converts a `ZbInputEvent` into a compact 16-byte `zb_proto::InputEventEntry` with zero
/// heap allocation.
#[inline]
pub const fn encode_zb_input_entry(event: ZbInputEvent, seq_delta: u8) -> InputEventEntry {
    match event {
        ZbInputEvent::MouseAbs { norm_x, norm_y } => InputEventEntry {
            x_or_dx: norm_x as i32,
            y_or_dy: norm_y as i32,
            code_or_aux: 0,
            modifiers: 0,
            seq_delta,
            ev_type: INPUT_EV_MOUSE_ABS,
        },
        ZbInputEvent::MouseRel { dx, dy } => InputEventEntry {
            x_or_dx: dx as i32,
            y_or_dy: dy as i32,
            code_or_aux: 0,
            modifiers: 0,
            seq_delta,
            ev_type: INPUT_EV_MOUSE_REL,
        },
        ZbInputEvent::MouseButton { button, pressed } => InputEventEntry {
            x_or_dx: if pressed { 1 } else { 0 },
            y_or_dy: 0,
            code_or_aux: button as u32,
            modifiers: 0,
            seq_delta,
            ev_type: INPUT_EV_MOUSE_BTN,
        },
        ZbInputEvent::MouseWheel { delta_x, delta_y } => InputEventEntry {
            x_or_dx: delta_x as i32,
            y_or_dy: delta_y as i32,
            code_or_aux: 0,
            modifiers: 0,
            seq_delta,
            ev_type: INPUT_EV_MOUSE_WHEEL,
        },
        ZbInputEvent::Key {
            hid_scancode,
            pressed,
            modifiers,
        } => InputEventEntry {
            x_or_dx: if pressed { 1 } else { 0 },
            y_or_dy: 0,
            code_or_aux: hid_scancode,
            modifiers: modifiers as u16,
            seq_delta,
            ev_type: INPUT_EV_KEY,
        },
        ZbInputEvent::Gamepad {
            slot_index,
            buttons,
            lt,
            rt,
            lx,
            ly,
            rx,
            ry,
        } => {
            let packed_left = ((lx as i32) << 16) | ((ly as u16) as i32);
            let packed_right = ((rx as i32) << 16) | ((ry as u16) as i32);
            let packed_triggers = (lt & 0xFF00) | (rt >> 8);
            InputEventEntry {
                x_or_dx: packed_left,
                y_or_dy: packed_right,
                code_or_aux: buttons,
                modifiers: packed_triggers,
                seq_delta: slot_index,
                ev_type: INPUT_EV_GAMEPAD,
            }
        }
    }
}

/// Decodes a 16-byte `zb_proto::InputEventEntry` back into a `ZbInputEvent` (returns `None` for
/// the `INPUT_EV_RELEASE_ALL` sentinel or unknown event types).
#[inline]
pub const fn decode_zb_input_entry(entry: &InputEventEntry) -> Option<ZbInputEvent> {
    match entry.ev_type {
        INPUT_EV_MOUSE_ABS => Some(ZbInputEvent::MouseAbs {
            norm_x: entry.x_or_dx as u32,
            norm_y: entry.y_or_dy as u32,
        }),
        INPUT_EV_MOUSE_REL => Some(ZbInputEvent::MouseRel {
            dx: entry.x_or_dx as i16,
            dy: entry.y_or_dy as i16,
        }),
        INPUT_EV_MOUSE_BTN => Some(ZbInputEvent::MouseButton {
            button: entry.code_or_aux as u8,
            pressed: entry.x_or_dx != 0,
        }),
        INPUT_EV_MOUSE_WHEEL => Some(ZbInputEvent::MouseWheel {
            delta_x: entry.x_or_dx as i16,
            delta_y: entry.y_or_dy as i16,
        }),
        INPUT_EV_KEY => Some(ZbInputEvent::Key {
            hid_scancode: entry.code_or_aux,
            pressed: entry.x_or_dx != 0,
            modifiers: entry.modifiers as u8,
        }),
        INPUT_EV_GAMEPAD => {
            let lx = (entry.x_or_dx >> 16) as i16;
            let ly = (entry.x_or_dx & 0xFFFF) as i16;
            let rx = (entry.y_or_dy >> 16) as i16;
            let ry = (entry.y_or_dy & 0xFFFF) as i16;
            let lt = entry.modifiers & 0xFF00;
            let rt = (entry.modifiers & 0x00FF) << 8;
            Some(ZbInputEvent::Gamepad {
                slot_index: entry.seq_delta,
                buttons: entry.code_or_aux,
                lt,
                rt,
                lx,
                ly,
                rx,
                ry,
            })
        }
        _ => None,
    }
}

/// Converts a `zb_input::InputEvent` (produced by `TouchArbitrator` / `HudRuntimeEngine`) into a
/// `ZbInputEvent` for lock-free SPSC submission.
#[inline]
pub fn input_event_to_zb(event: InputEvent) -> ZbInputEvent {
    match event {
        InputEvent::MouseMoveAbs { norm_x, norm_y } => ZbInputEvent::MouseAbs { norm_x, norm_y },
        InputEvent::MouseMoveRel { dx, dy } => ZbInputEvent::MouseRel { dx, dy },
        InputEvent::MouseButton { button, pressed } => {
            ZbInputEvent::MouseButton { button, pressed }
        }
        InputEvent::MouseWheel { delta_x, delta_y } => {
            ZbInputEvent::MouseWheel { delta_x, delta_y }
        }
        InputEvent::Key {
            hid: HidKeyCode(code),
            pressed,
            modifiers,
        } => ZbInputEvent::Key {
            hid_scancode: u32::from(code),
            pressed,
            modifiers,
        },
        InputEvent::Gamepad(GamepadState {
            slot_index,
            buttons,
            left_trigger,
            right_trigger,
            left_stick_x,
            left_stick_y,
            right_stick_x,
            right_stick_y,
            ..
        }) => ZbInputEvent::Gamepad {
            slot_index,
            buttons,
            lt: left_trigger,
            rt: right_trigger,
            lx: left_stick_x,
            ly: left_stick_y,
            rx: right_stick_x,
            ry: right_stick_y,
        },
    }
}

/// Client-side input intelligence bundle integrating `zb-input` components:
/// - `CursorShapeCache` (64-entry LRU cache for hardware cursor shapes)
/// - `RelativeMouseHeuristic` (FPS relative mouse lock heuristic)
/// - `TouchArbitrator` + optional `HudRuntimeEngine` (Android/mobile dual-mode touch & game HUD)
pub struct ClientInputSubsystem {
    pub cursor_cache: CursorShapeCache,
    pub relative_mouse: RelativeMouseHeuristic,
    pub touch_arbitrator: TouchArbitrator,
    pub hud_engine: Option<HudRuntimeEngine>,
    action_scratch: Vec<TouchAction>,
}

impl ClientInputSubsystem {
    /// Creates a client input subsystem sized to the initial viewport dimensions.
    pub fn new(width: u32, height: u32) -> Self {
        let surface = TouchSurfaceSpec::new(width.max(1) as f32, height.max(1) as f32, 1.0);
        Self {
            cursor_cache: CursorShapeCache::new(),
            relative_mouse: RelativeMouseHeuristic::new(),
            touch_arbitrator: TouchArbitrator::new(
                TouchInteractionMode::TrackpadPointer,
                surface,
                TouchArbitratorConfig::default(),
            ),
            hud_engine: None,
            action_scratch: Vec::with_capacity(16),
        }
    }

    /// Loads and validates a programmable game virtual HUD profile (FPS / MOBA / ARPG / custom).
    pub fn load_hud_profile(
        &mut self,
        profile: HudLayoutProfile,
        surface: TouchSurfaceSpec,
    ) -> Result<(), HudValidationError> {
        let engine = HudRuntimeEngine::new(profile, surface)?;
        self.hud_engine = Some(engine);
        Ok(())
    }

    /// Processes a touch pointer event through `TouchArbitrator` + optional `HudRuntimeEngine`
    /// and forwards all resulting remote input actions directly into `producer` (lock-free SPSC).
    ///
    /// Returns `(forwarded_inputs, viewport_zoom_opt, gyro_active_opt)`.
    pub fn process_touch_into_spsc(
        &mut self,
        ev: TouchPointerEvent,
        producer: &SessionInputProducer,
    ) -> Result<(usize, Option<f32>, Option<bool>), FfiError> {
        self.action_scratch.clear();
        self.touch_arbitrator.process_touch_with_hud(
            ev,
            self.hud_engine.as_mut(),
            &mut self.action_scratch,
        );

        let mut forwarded = 0usize;
        let mut zoom = None;
        let mut gyro = None;

        for action in self.action_scratch.drain(..) {
            match action {
                TouchAction::Input(input_ev) => {
                    producer.try_push(input_event_to_zb(input_ev))?;
                    forwarded += 1;
                }
                TouchAction::ViewportZoom { scale_factor, .. } => {
                    zoom = Some(scale_factor);
                }
                TouchAction::GyroAimActive(active) => {
                    gyro = Some(active);
                }
            }
        }

        Ok((forwarded, zoom, gyro))
    }

    /// Releases any held HUD virtual controls into the SPSC input queue (e.g. on disconnect).
    pub fn release_hud_controls(&mut self, producer: &SessionInputProducer) {
        self.action_scratch.clear();
        if let Some(hud) = self.hud_engine.as_mut() {
            hud.release_all(&mut self.action_scratch);
        }
        for action in self.action_scratch.drain(..) {
            if let TouchAction::Input(input_ev) = action {
                let _ = producer.try_push(input_event_to_zb(input_ev));
            }
        }
    }
}
