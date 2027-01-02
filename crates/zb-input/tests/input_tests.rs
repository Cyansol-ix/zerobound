use std::sync::Mutex;
use zb_input::{
    android_keycode_to_hid, build_display_topology, encode_batch_header, encode_discrete_event,
    hid, hid_to_android_keycode, hid_to_mac_keycode, hid_to_win_scancode, mac_keycode_to_hid,
    norm_to_host_abs, norm_to_mac_logical, norm_to_win_virtual, win_scancode_to_hid,
    win_virtual_to_host_abs, AltGrDeduplicator, ClientCoordMapper, CoordinateTarget,
    DiscreteEventKind, DiscreteInputEvent, DisplayRect, GamepadState, HidKeyCode,
    InputBatchHeader, InputError, InputEvent, InputInjector, InputRedundancyPacker,
    InputRedundancyReceiver, InputWatchdog, InputWatchdogPolicy, KeyTransition, LetterboxViewport,
    MacCapsLockPulseSynthesizer, MacDisplayBounds, ModifierMappingProfile, ModifierRemapper,
    NormalizedCoord, PressedKeysBitset, RedundancyError, RemapDirection, WatchdogAction,
    WinScanCode, LAN_INPUT_REDUNDANCY_N, MAX_BATCH_EVENTS, MIGRATION_HOLD_MS, NORM_COORD_MAX,
    STUCK_KEY_TIMEOUT_MS, WAN_INPUT_REDUNDANCY_N, WIN_SCANCODE_PAUSE,
};
use zb_proto::{PathProfile, PathState};

// ============================================================================
// Mock InputInjector for Watchdog verification
// ============================================================================

#[derive(Default)]
struct RecordingInjector {
    events: Mutex<Vec<InputEvent>>,
    release_all_calls: Mutex<u32>,
    removed_gamepads: Mutex<Vec<u8>>,
}

impl RecordingInjector {
    fn take_events(&self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    fn release_all_count(&self) -> u32 {
        *self.release_all_calls.lock().unwrap()
    }

    fn removed_gamepads(&self) -> Vec<u8> {
        self.removed_gamepads.lock().unwrap().clone()
    }
}

impl InputInjector for RecordingInjector {
    fn inject(&self, event: InputEvent) -> Result<(), InputError> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }

    fn ensure_virtual_gamepad(&mut self, _slot_index: u8) -> Result<(), InputError> {
        Ok(())
    }

    fn remove_virtual_gamepad(&mut self, slot_index: u8) -> Result<(), InputError> {
        self.removed_gamepads.lock().unwrap().push(slot_index);
        Ok(())
    }

    fn release_all_keys(&self) {
        *self.release_all_calls.lock().unwrap() += 1;
    }
}

// ============================================================================
// 1. Scancode Static LUT Roundtrip Tests
// ============================================================================

#[test]
fn lut_roundtrip_letters_numbers_function_arrows_modifiers() {
    // Letters A..Z (0x04..=0x1D)
    for code in 0x04..=0x1Du8 {
        let h = HidKeyCode(code);
        let win = hid_to_win_scancode(h).expect("letter must map to WinScanCode");
        assert!(!win.extended, "letter {code:#x} must not be extended");
        assert_eq!(win_scancode_to_hid(win), Some(h));

        let mac = hid_to_mac_keycode(h).expect("letter must map to macOS CGKeyCode");
        assert_eq!(mac_keycode_to_hid(mac), Some(h));

        let android = hid_to_android_keycode(h).expect("letter must map to Android KeyCode");
        assert_eq!(android_keycode_to_hid(android), Some(h));
    }

    // Top-row digits 1..0 (0x1E..=0x27)
    for code in 0x1E..=0x27u8 {
        let h = HidKeyCode(code);
        let win = hid_to_win_scancode(h).expect("digit must map to WinScanCode");
        assert!(!win.extended);
        assert_eq!(win_scancode_to_hid(win), Some(h));

        let mac = hid_to_mac_keycode(h).expect("digit must map to macOS CGKeyCode");
        assert_eq!(mac_keycode_to_hid(mac), Some(h));

        let android = hid_to_android_keycode(h).expect("digit must map to Android KeyCode");
        assert_eq!(android_keycode_to_hid(android), Some(h));
    }

    // Function keys F1..F12 (0x3A..=0x45)
    for code in 0x3A..=0x45u8 {
        let h = HidKeyCode(code);
        let win = hid_to_win_scancode(h).expect("F-key must map to WinScanCode");
        assert!(!win.extended);
        assert_eq!(win_scancode_to_hid(win), Some(h));

        let mac = hid_to_mac_keycode(h).expect("F-key must map to macOS CGKeyCode");
        assert_eq!(mac_keycode_to_hid(mac), Some(h));

        let android = hid_to_android_keycode(h).expect("F-key must map to Android KeyCode");
        assert_eq!(android_keycode_to_hid(android), Some(h));
    }

    // All 8 modifiers (0xE0..=0xE7)
    for code in 0xE0..=0xE7u8 {
        let h = HidKeyCode(code);
        let win = hid_to_win_scancode(h).expect("modifier must map to WinScanCode");
        assert_eq!(win_scancode_to_hid(win), Some(h));

        let mac = hid_to_mac_keycode(h).expect("modifier must map to macOS CGKeyCode");
        assert_eq!(mac_keycode_to_hid(mac), Some(h));

        let android = hid_to_android_keycode(h).expect("modifier must map to Android KeyCode");
        assert_eq!(android_keycode_to_hid(android), Some(h));
    }

    // Navigation & arrow keys (0x49..=0x52)
    for code in 0x49..=0x52u8 {
        let h = HidKeyCode(code);
        let win = hid_to_win_scancode(h).expect("nav/arrow key must map to WinScanCode");
        assert!(win.extended, "nav/arrow key {code:#x} must have E0 extended flag");
        assert_eq!(win_scancode_to_hid(win), Some(h));

        let mac = hid_to_mac_keycode(h).expect("nav/arrow key must map to macOS CGKeyCode");
        assert_eq!(mac_keycode_to_hid(mac), Some(h));

        let android = hid_to_android_keycode(h).expect("nav/arrow key must map to Android KeyCode");
        assert_eq!(android_keycode_to_hid(android), Some(h));
    }
}

#[test]
fn lut_verifies_windows_extended_and_special_keys() {
    let expected_extended = [
        (hid::PRINT_SCREEN, 0x37),
        (hid::INSERT, 0x52),
        (hid::HOME, 0x47),
        (hid::PAGE_UP, 0x49),
        (hid::DELETE, 0x53),
        (hid::END, 0x4F),
        (hid::PAGE_DOWN, 0x51),
        (hid::ARROW_RIGHT, 0x4D),
        (hid::ARROW_LEFT, 0x4B),
        (hid::ARROW_DOWN, 0x50),
        (hid::ARROW_UP, 0x48),
        (hid::KP_DIVIDE, 0x35),
        (hid::KP_ENTER, 0x1C),
        (hid::APPLICATION, 0x5D),
        (hid::LEFT_GUI, 0x5B),
        (hid::RIGHT_CONTROL, 0x1D),
        (hid::RIGHT_ALT, 0x38),
        (hid::RIGHT_GUI, 0x5C),
    ];

    for (key, scan) in expected_extended {
        let mapped = hid_to_win_scancode(key).expect("extended key must be mapped");
        assert_eq!(mapped, WinScanCode::extended(scan), "mismatch for {key:?}");
        assert_eq!(win_scancode_to_hid(mapped), Some(key));
    }

    // Distinguish extended vs non-extended twins on Windows Set 1.
    assert_eq!(hid_to_win_scancode(hid::ENTER), Some(WinScanCode::normal(0x1C)));
    assert_eq!(hid_to_win_scancode(hid::KP_ENTER), Some(WinScanCode::extended(0x1C)));
    assert_eq!(hid_to_win_scancode(hid::LEFT_CONTROL), Some(WinScanCode::normal(0x1D)));
    assert_eq!(hid_to_win_scancode(hid::RIGHT_CONTROL), Some(WinScanCode::extended(0x1D)));
    assert_eq!(hid_to_win_scancode(hid::LEFT_ALT), Some(WinScanCode::normal(0x38)));
    assert_eq!(hid_to_win_scancode(hid::RIGHT_ALT), Some(WinScanCode::extended(0x38)));
    assert_eq!(hid_to_win_scancode(hid::SLASH), Some(WinScanCode::normal(0x35)));
    assert_eq!(hid_to_win_scancode(hid::KP_DIVIDE), Some(WinScanCode::extended(0x35)));
    assert_eq!(hid_to_win_scancode(hid::LEFT_SHIFT), Some(WinScanCode::normal(0x2A)));
    assert_eq!(hid_to_win_scancode(hid::RIGHT_SHIFT), Some(WinScanCode::normal(0x36)));

    // Special Pause vs NumLock disambiguation.
    assert_eq!(
        hid_to_win_scancode(hid::PAUSE),
        Some(WinScanCode::normal(WIN_SCANCODE_PAUSE))
    );
    assert_eq!(
        win_scancode_to_hid(WinScanCode::normal(WIN_SCANCODE_PAUSE)),
        Some(hid::PAUSE)
    );
    assert_eq!(hid_to_win_scancode(hid::NUM_LOCK), Some(WinScanCode::normal(0x45)));
    assert_eq!(win_scancode_to_hid(WinScanCode::normal(0x45)), Some(hid::NUM_LOCK));

    // Spot-check doc 03 Android DEL vs FORWARD_DEL and macOS Delete vs ForwardDelete.
    assert_eq!(hid_to_android_keycode(hid::BACKSPACE), Some(67));
    assert_eq!(hid_to_android_keycode(hid::DELETE), Some(112));
    assert_eq!(hid_to_mac_keycode(hid::BACKSPACE), Some(0x33));
    assert_eq!(hid_to_mac_keycode(hid::DELETE), Some(0x75));

    // Out-of-range inputs return None safely.
    assert_eq!(win_scancode_to_hid(WinScanCode::normal(0xFFFF)), None);
    assert_eq!(mac_keycode_to_hid(200), None);
    assert_eq!(android_keycode_to_hid(999), None);
}

// ============================================================================
// 2. ModifierRemapper, AltGrDeduplicator & MacCapsLockPulseSynthesizer Tests
// ============================================================================

#[test]
fn modifier_remapper_all_three_profiles_both_directions() {
    // Profile 1: ProductivitySwap (Mac->Win)
    let mut mac_to_win_prod =
        ModifierRemapper::new(ModifierMappingProfile::ProductivitySwap, RemapDirection::MacToWin);
    assert_eq!(mac_to_win_prod.remap_key_base(hid::LEFT_GUI), hid::LEFT_CONTROL);
    assert_eq!(mac_to_win_prod.remap_key_base(hid::RIGHT_GUI), hid::RIGHT_CONTROL);
    assert_eq!(mac_to_win_prod.remap_key_base(hid::LEFT_CONTROL), hid::LEFT_GUI);
    assert_eq!(mac_to_win_prod.remap_key_base(hid::RIGHT_CONTROL), hid::RIGHT_GUI);
    assert_eq!(mac_to_win_prod.remap_key_base(hid::LEFT_ALT), hid::LEFT_ALT);
    assert_eq!(mac_to_win_prod.remap_key_base(hid::RIGHT_ALT), hid::RIGHT_ALT);
    assert_eq!(
        mac_to_win_prod.process_key(hid::LEFT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    assert_eq!(
        mac_to_win_prod.process_key(hid::C, true).as_slice(),
        &[KeyTransition::new(hid::C, true)]
    );
    assert_eq!(
        mac_to_win_prod.process_key(hid::LEFT_GUI, false).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, false)]
    );

    // Profile 1: ProductivitySwap (Win->Mac)
    let win_to_mac_prod =
        ModifierRemapper::new(ModifierMappingProfile::ProductivitySwap, RemapDirection::WinToMac);
    assert_eq!(win_to_mac_prod.remap_key_base(hid::LEFT_CONTROL), hid::LEFT_GUI);
    assert_eq!(win_to_mac_prod.remap_key_base(hid::RIGHT_CONTROL), hid::RIGHT_GUI);
    assert_eq!(win_to_mac_prod.remap_key_base(hid::LEFT_GUI), hid::LEFT_CONTROL);
    assert_eq!(win_to_mac_prod.remap_key_base(hid::RIGHT_GUI), hid::RIGHT_CONTROL);
    assert_eq!(win_to_mac_prod.remap_key_base(hid::LEFT_ALT), hid::LEFT_ALT);

    // Profile 2: RawGamePassthrough (strict 1:1 both directions)
    for dir in [RemapDirection::MacToWin, RemapDirection::WinToMac] {
        let raw = ModifierRemapper::new(ModifierMappingProfile::RawGamePassthrough, dir);
        for m in [
            hid::LEFT_CONTROL,
            hid::LEFT_SHIFT,
            hid::LEFT_ALT,
            hid::LEFT_GUI,
            hid::RIGHT_CONTROL,
            hid::RIGHT_SHIFT,
            hid::RIGHT_ALT,
            hid::RIGHT_GUI,
        ] {
            assert_eq!(raw.remap_key_base(m), m);
        }
    }

    // Profile 3: CmdToAltSwap (Mac->Win: Cmd+Tab -> Alt+Tab, Cmd+C -> Ctrl+C)
    let mut mac_to_win_swap =
        ModifierRemapper::new(ModifierMappingProfile::CmdToAltSwap, RemapDirection::MacToWin);
    // Cmd+C stays Ctrl+C
    assert_eq!(
        mac_to_win_swap.process_key(hid::LEFT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    assert_eq!(
        mac_to_win_swap.process_key(hid::C, true).as_slice(),
        &[KeyTransition::new(hid::C, true)]
    );
    assert_eq!(
        mac_to_win_swap.process_key(hid::LEFT_GUI, false).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, false)]
    );
    // Cmd+Tab upgrades held LCtrl -> LAlt and releases LAlt on Cmd Up
    assert_eq!(
        mac_to_win_swap.process_key(hid::LEFT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    assert_eq!(
        mac_to_win_swap.process_key(hid::TAB, true).as_slice(),
        &[
            KeyTransition::new(hid::LEFT_CONTROL, false),
            KeyTransition::new(hid::LEFT_ALT, true),
            KeyTransition::new(hid::TAB, true),
        ]
    );
    // Second Tab while Cmd still held does not re-toggle LAlt
    assert_eq!(
        mac_to_win_swap.process_key(hid::TAB, true).as_slice(),
        &[KeyTransition::new(hid::TAB, true)]
    );
    assert_eq!(
        mac_to_win_swap.process_key(hid::LEFT_GUI, false).as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, false)]
    );

    // Profile 3: CmdToAltSwap (Win->Mac: Alt+Tab -> Cmd+Tab, Ctrl+C -> Cmd+C)
    let mut win_to_mac_swap =
        ModifierRemapper::new(ModifierMappingProfile::CmdToAltSwap, RemapDirection::WinToMac);
    assert_eq!(
        win_to_mac_swap.process_key(hid::LEFT_ALT, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, true)]
    );
    assert_eq!(
        win_to_mac_swap.process_key(hid::TAB, true).as_slice(),
        &[
            KeyTransition::new(hid::LEFT_ALT, false),
            KeyTransition::new(hid::LEFT_GUI, true),
            KeyTransition::new(hid::TAB, true),
        ]
    );
    assert_eq!(
        win_to_mac_swap.process_key(hid::LEFT_ALT, false).as_slice(),
        &[KeyTransition::new(hid::LEFT_GUI, false)]
    );

    // Hot-switching profile mid-key-hold still releases the exact emitted key (no stuck key).
    let mut hot =
        ModifierRemapper::new(ModifierMappingProfile::ProductivitySwap, RemapDirection::MacToWin);
    assert_eq!(
        hot.process_key(hid::LEFT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    hot.set_profile(ModifierMappingProfile::RawGamePassthrough);
    assert_eq!(
        hot.process_key(hid::LEFT_GUI, false).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, false)]
    );
}

#[test]
fn altgr_deduplicator_suppresses_fake_lctrl_within_1ms() {
    let mut dedup = AltGrDeduplicator::new();

    // Windows injects fake LControl Down at t=10_000us followed by RMenu Down at t=10_500us (<= 1ms).
    let b1 = dedup.process(hid::LEFT_CONTROL, true, 10_000);
    assert!(b1.is_empty());
    assert!(dedup.has_pending());

    let b2 = dedup.process(hid::RIGHT_ALT, true, 10_500);
    assert_eq!(b2.as_slice(), &[KeyTransition::new(hid::RIGHT_ALT, true)]);
    assert!(dedup.is_altgr_active());
    assert!(!dedup.has_pending());

    // Release pair: fake LControl Up at t=50_000us + RMenu Up at t=51_000us (exact 1ms boundary).
    let b3 = dedup.process(hid::LEFT_CONTROL, false, 50_000);
    assert!(b3.is_empty());
    let b4 = dedup.process(hid::RIGHT_ALT, false, 51_000);
    assert_eq!(b4.as_slice(), &[KeyTransition::new(hid::RIGHT_ALT, false)]);
    assert!(!dedup.is_altgr_active());

    // Genuine LControl followed by RAlt > 1ms later (1_500us): both emitted.
    assert!(dedup.process(hid::LEFT_CONTROL, true, 100_000).is_empty());
    let b5 = dedup.process(hid::RIGHT_ALT, true, 101_500);
    assert_eq!(
        b5.as_slice(),
        &[
            KeyTransition::new(hid::LEFT_CONTROL, true),
            KeyTransition::new(hid::RIGHT_ALT, true),
        ]
    );

    // Genuine Ctrl+C: immediate flush with zero waiting.
    dedup.reset();
    assert!(dedup.process(hid::LEFT_CONTROL, true, 200_000).is_empty());
    let b6 = dedup.process(hid::C, true, 200_100);
    assert_eq!(
        b6.as_slice(),
        &[
            KeyTransition::new(hid::LEFT_CONTROL, true),
            KeyTransition::new(hid::C, true),
        ]
    );

    // Standalone LControl expires after > 1ms via poll_expired.
    assert!(dedup.process(hid::LEFT_CONTROL, true, 300_000).is_empty());
    assert_eq!(dedup.poll_expired(301_000), None);
    assert_eq!(
        dedup.poll_expired(301_001),
        Some(KeyTransition::new(hid::LEFT_CONTROL, true))
    );
}

#[test]
fn mac_capslock_pulse_synthesizer_emits_down_up_on_toggle_only() {
    let mut synth = MacCapsLockPulseSynthesizer::new(false);
    // Unchanged flag (e.g. Shift pressed while CapsLock off) -> no pulse.
    assert_eq!(synth.on_flags_changed(false), None);
    // CapsLock turned ON -> Down(0x39) + Up(0x39).
    assert_eq!(
        synth.on_flags_changed(true),
        Some([
            KeyTransition::new(hid::CAPS_LOCK, true),
            KeyTransition::new(hid::CAPS_LOCK, false),
        ])
    );
    assert!(synth.is_caps_lock_on());
    // Still ON -> no pulse.
    assert_eq!(synth.on_flags_changed(true), None);
    // CapsLock turned OFF -> Down(0x39) + Up(0x39).
    assert_eq!(
        synth.on_flags_changed(false),
        Some([
            KeyTransition::new(hid::CAPS_LOCK, true),
            KeyTransition::new(hid::CAPS_LOCK, false),
        ])
    );
    // sync_state updates quietly without emitting a pulse.
    synth.sync_state(true);
    assert!(synth.is_caps_lock_on());
    assert_eq!(synth.on_flags_changed(true), None);
}

// ============================================================================
// 3. InputRedundancyPacker / Receiver Tests (LAN N=3 & WAN N=5 Drop Survival)
// ============================================================================

#[test]
fn redundancy_lan_n3_survives_3_consecutive_dropped_packets_zero_lost_keyup() {
    let mut packer = InputRedundancyPacker::new(PathProfile::Lan { fec_ratio_pct: 10 });
    assert_eq!(packer.redundancy_n(), LAN_INPUT_REDUNDANCY_N);
    let mut receiver = InputRedundancyReceiver::new();

    // Stream of 6 single-event packets: W Down, Shift Down, W Up, Shift Up, Space Down, Space Up.
    let sequence = [
        (DiscreteEventKind::KeyDown, hid::W.0, 0i16),
        (DiscreteEventKind::KeyDown, hid::LEFT_SHIFT.0, 0),
        (DiscreteEventKind::KeyUp, hid::W.0, 0),
        (DiscreteEventKind::KeyUp, hid::LEFT_SHIFT.0, 0),
        (DiscreteEventKind::KeyDown, hid::SPACE.0, 0),
        (DiscreteEventKind::KeyUp, hid::SPACE.0, 0),
    ];

    let mut wire_packets = Vec::new();
    for (kind, code, val) in sequence {
        packer.push_event(kind, code, val).unwrap();
        let mut buf = [0u8; 128];
        let written = packer.pack_batch(&mut buf).unwrap();
        wire_packets.push(buf[..written].to_vec());
    }

    // Deliver packet 0 (seq=1), DROP packets 1, 2, 3 (3 consecutive dropped packets including W Up & Shift Up!),
    // then deliver packet 4 (seq=5, carrying redundant seq=2,3,4) and packet 5 (seq=6).
    let mut applied = Vec::new();
    let d0 = receiver.process_batch(&wire_packets[0]).unwrap();
    applied.extend_from_slice(d0.events());

    // Packets 1, 2, 3 dropped on the wire!
    let d4 = receiver.process_batch(&wire_packets[4]).unwrap();
    assert_eq!(d4.header.redundant_count, 3);
    assert_eq!(d4.recovered_count(), 3);
    applied.extend_from_slice(d4.events());

    let d5 = receiver.process_batch(&wire_packets[5]).unwrap();
    assert_eq!(d5.len(), 1);
    applied.extend_from_slice(d5.events());

    // Verify ALL 6 events arrived in exact ascending sequence order with zero lost KeyUp events.
    assert_eq!(applied.len(), sequence.len());
    for (i, (ev, &(exp_kind, exp_code, exp_val))) in applied.iter().zip(sequence.iter()).enumerate()
    {
        let seq = ev.event_seq;
        let val = ev.value;
        assert_eq!(seq, (i + 1) as u32);
        assert_eq!(ev.kind, exp_kind as u8);
        assert_eq!(ev.code, exp_code);
        assert_eq!(val, exp_val);
    }
    assert_eq!(receiver.last_applied_event_seq(), 6);

    // Replaying an already-delivered old packet must produce 0 events (strict dedup).
    let replay = receiver.process_batch(&wire_packets[2]).unwrap();
    assert!(replay.is_empty());
}

#[test]
fn redundancy_wan_n5_survives_5_consecutive_dropped_packets_zero_lost_keyup() {
    let mut packer = InputRedundancyPacker::new(PathProfile::default());
    assert_eq!(packer.redundancy_n(), WAN_INPUT_REDUNDANCY_N);
    let mut receiver = InputRedundancyReceiver::new();

    // 8 discrete events including multiple KeyUps and MouseBtnDown/Up.
    let sequence = [
        (DiscreteEventKind::KeyDown, hid::A.0, 0i16),
        (DiscreteEventKind::KeyDown, hid::D.0, 0),
        (DiscreteEventKind::MouseBtnDown, 0, 0),
        (DiscreteEventKind::KeyUp, hid::A.0, 0),
        (DiscreteEventKind::MouseBtnUp, 0, 0),
        (DiscreteEventKind::KeyUp, hid::D.0, 0),
        (DiscreteEventKind::KeyDown, hid::E.0, 0),
        (DiscreteEventKind::KeyUp, hid::E.0, 0),
    ];

    let mut wire_packets = Vec::new();
    for (kind, code, val) in sequence {
        packer.push_event(kind, code, val).unwrap();
        let mut buf = [0u8; 128];
        let written = packer.pack_batch(&mut buf).unwrap();
        wire_packets.push(buf[..written].to_vec());
    }

    let mut applied = Vec::new();
    // Deliver packet 0 (seq=1).
    applied.extend_from_slice(receiver.process_batch(&wire_packets[0]).unwrap().events());

    // DROP 5 consecutive packets: indices 1, 2, 3, 4, 5 (seq=2, 3, 4, 5, 6)!
    // Deliver packet 6 (seq=7, carrying redundant seq=2,3,4,5,6).
    let d6 = receiver.process_batch(&wire_packets[6]).unwrap();
    assert_eq!(d6.header.redundant_count, 5);
    assert_eq!(d6.recovered_count(), 5);
    assert_eq!(d6.mouse_btn_mask(), 0); // MouseBtn 0 was released in seq=5
    applied.extend_from_slice(d6.events());

    // Deliver packet 7 (seq=8).
    applied.extend_from_slice(receiver.process_batch(&wire_packets[7]).unwrap().events());

    assert_eq!(applied.len(), sequence.len());
    for (i, (ev, &(exp_kind, exp_code, _))) in applied.iter().zip(sequence.iter()).enumerate() {
        let seq = ev.event_seq;
        assert_eq!(seq, (i + 1) as u32);
        assert_eq!(ev.kind, exp_kind as u8);
        assert_eq!(ev.code, exp_code);
    }
    assert_eq!(receiver.last_applied_event_seq(), 8);
    assert_eq!(receiver.total_recovered_events(), 5);
}

#[test]
fn redundancy_dynamic_loss_escalation_and_error_guards() {
    let mut packer = InputRedundancyPacker::new(PathProfile::Lan { fec_ratio_pct: 5 });
    assert_eq!(packer.redundancy_n(), 3);

    // High loss (> 1.5%) escalates LAN redundancy to N=5.
    packer.update_loss_rate_permille(20);
    assert_eq!(packer.redundancy_n(), 5);

    // Loss drops back to <= 1.5%: restores N=3.
    packer.update_loss_rate_permille(10);
    assert_eq!(packer.redundancy_n(), 3);

    // BufferTooSmall error preserves pending events without dropping them.
    packer.push_event(DiscreteEventKind::KeyDown, hid::W.0, 0).unwrap();
    let mut tiny = [0u8; 4];
    assert_eq!(
        packer.pack_batch(&mut tiny),
        Err(RedundancyError::BufferTooSmall {
            expected: 12,
            actual: 4
        })
    );
    assert_eq!(packer.pending_len(), 1);

    let mut exact = [0u8; 12];
    assert_eq!(packer.pack_batch(&mut exact), Ok(12));
    assert_eq!(packer.pending_len(), 0);

    // Truncated packet is rejected cleanly.
    let mut receiver = InputRedundancyReceiver::new();
    assert_eq!(
        receiver.process_batch(&exact[..8]).unwrap_err(),
        RedundancyError::TruncatedPacket {
            expected: 12,
            actual: 8
        }
    );
}

// ============================================================================
// 4. InputWatchdog Tests (300ms Active / 600ms Migration Hold & Reconciliation)
// ============================================================================

#[test]
fn watchdog_fires_at_300ms_in_active_state_in_reverse_order() {
    let injector = RecordingInjector::default();
    let mut wd = InputWatchdog::new(InputWatchdogPolicy::default(), 1_000);

    // Press W (0x1A), Space (0x2C), LeftShift (0xE1), mouse buttons 0 & 2, and a gamepad stick.
    wd.on_key_event(hid::W, true, 1_000);
    wd.on_key_event(hid::SPACE, true, 1_000);
    wd.on_key_event(hid::LEFT_SHIFT, true, 1_000);
    wd.on_mouse_button(0, true, 1_000);
    wd.on_mouse_button(2, true, 1_000);
    wd.on_gamepad_state(
        GamepadState {
            slot_index: 0,
            profile_hint: 0,
            buttons: 0x1000,
            left_trigger: 30_000,
            right_trigger: 0,
            left_stick_x: 16_000,
            left_stick_y: -12_000,
            right_stick_x: 0,
            right_stick_y: 0,
            report_seq: 1,
            battery_level: 100,
            flags: 1,
        },
        1_000,
    );

    // At 299ms elapsed: still healthy, nothing released.
    assert_eq!(
        wd.tick(1_000 + STUCK_KEY_TIMEOUT_MS - 1, &injector),
        WatchdogAction::ActiveHealthy
    );
    assert!(injector.take_events().is_empty());
    assert_eq!(injector.release_all_count(), 0);

    // At exactly 300ms elapsed: triggers emergency release!
    let action = wd.tick(1_000 + STUCK_KEY_TIMEOUT_MS, &injector);
    match action {
        WatchdogAction::ActiveTimeoutReleased(summary) => {
            assert_eq!(summary.keys_released, 3);
            assert_eq!(summary.mouse_buttons_released, 2);
            assert_eq!(summary.gamepads_neutralized, 1);
        }
        other => panic!("expected ActiveTimeoutReleased, got {other:?}"),
    }

    let events = injector.take_events();
    // Keys must be released in strictly reverse HID order: LeftShift (0xE1), Space (0x2C), W (0x1A).
    assert_eq!(
        events[0],
        InputEvent::Key {
            hid: hid::LEFT_SHIFT,
            pressed: false,
            modifiers: 0,
        }
    );
    assert_eq!(
        events[1],
        InputEvent::Key {
            hid: hid::SPACE,
            pressed: false,
            modifiers: 0,
        }
    );
    assert_eq!(
        events[2],
        InputEvent::Key {
            hid: hid::W,
            pressed: false,
            modifiers: 0,
        }
    );
    // Mouse buttons released.
    assert_eq!(
        events[3],
        InputEvent::MouseButton {
            button: 2,
            pressed: false
        }
    );
    assert_eq!(
        events[4],
        InputEvent::MouseButton {
            button: 0,
            pressed: false
        }
    );
    // Gamepad neutralized.
    match events[5] {
        InputEvent::Gamepad(gp) => {
            let buttons = gp.buttons;
            let lt = gp.left_trigger;
            let lx = gp.left_stick_x;
            assert_eq!(buttons, 0);
            assert_eq!(lt, 0);
            assert_eq!(lx, 0);
        }
        other => panic!("expected neutralized gamepad event, got {other:?}"),
    }
    assert_eq!(injector.release_all_count(), 1);
    assert!(!wd.pressed_keys().any_pressed());
    assert_eq!(wd.mouse_btn_mask(), 0);
    assert_eq!(wd.tick(1_500, &injector), WatchdogAction::Idle);
}

#[test]
fn watchdog_holds_at_450ms_in_migration_and_reconciles_on_recovery() {
    let injector = RecordingInjector::default();
    let mut wd = InputWatchdog::new(InputWatchdogPolicy::default(), 0);

    // Player holds W + LeftShift + LeftMouse while running.
    wd.on_key_event(hid::W, true, 0);
    wd.on_key_event(hid::LEFT_SHIFT, true, 0);
    wd.on_mouse_button(0, true, 0);

    // Wi-Fi -> 5G migration begins at t=50ms.
    wd.set_path_state(PathState::PathMigrating, 50);

    // At t=450ms (> 300ms active timeout, < 600ms migration hold): MUST hold cleanly!
    assert_eq!(
        wd.tick(450, &injector),
        WatchdogAction::MigrationHolding { elapsed_ms: 450 }
    );
    assert!(injector.take_events().is_empty());
    assert_eq!(injector.release_all_count(), 0);
    assert!(wd.pressed_keys().is_pressed(hid::W.0));
    assert!(wd.pressed_keys().is_pressed(hid::LEFT_SHIFT.0));
    assert_eq!(wd.mouse_btn_mask(), 0b0000_0001);

    // Migration completes at t=500ms: client reports W still held, LeftShift released,
    // Space newly pressed, LeftMouse released, RightMouse newly pressed.
    let mut remote_keys = PressedKeysBitset::new();
    remote_keys.set(hid::W.0, true);
    remote_keys.set(hid::SPACE.0, true);
    let remote_mouse = 0b0000_0010; // button 1 pressed, button 0 released

    let summary = wd.on_migration_recovered(500, &remote_keys, remote_mouse, &injector);
    assert_eq!(summary.keys_released, 1); // LeftShift
    assert_eq!(summary.keys_pressed, 1); // Space
    assert_eq!(summary.mouse_buttons_released, 1); // button 0
    assert_eq!(summary.mouse_buttons_pressed, 1); // button 1
    assert_eq!(wd.policy().path_state, PathState::Active);

    let events = injector.take_events();
    assert_eq!(
        events,
        vec![
            InputEvent::Key {
                hid: hid::LEFT_SHIFT,
                pressed: false,
                modifiers: 0
            },
            InputEvent::Key {
                hid: hid::SPACE,
                pressed: true,
                modifiers: 0
            },
            InputEvent::MouseButton {
                button: 0,
                pressed: false
            },
            InputEvent::MouseButton {
                button: 1,
                pressed: true
            },
        ]
    );
    // W was held before and after recovery, so it must NEVER bounce!
    assert!(wd.pressed_keys().is_pressed(hid::W.0));
    assert!(wd.pressed_keys().is_pressed(hid::SPACE.0));
    assert!(!wd.pressed_keys().is_pressed(hid::LEFT_SHIFT.0));
    assert_eq!(wd.mouse_btn_mask(), remote_mouse);
}

#[test]
fn watchdog_fires_at_600ms_on_failed_migration_and_pauses_gamepad_removal() {
    let mut injector = RecordingInjector::default();
    let mut wd = InputWatchdog::new(InputWatchdogPolicy::default(), 0);

    wd.on_key_event(hid::W, true, 0);
    wd.on_gamepad_state(
        GamepadState {
            slot_index: 1,
            profile_hint: 0,
            buttons: 0x0001,
            left_trigger: 0,
            right_trigger: 65_535,
            left_stick_x: 0,
            left_stick_y: 32_767,
            right_stick_x: 0,
            right_stick_y: 0,
            report_seq: 10,
            battery_level: 80,
            flags: 1,
        },
        0,
    );
    wd.set_path_state(PathState::RelayToP2pUpgrade, 100);

    // At 450ms and 599ms: held without release; gamepad removal paused.
    assert_eq!(
        wd.tick(450, &injector),
        WatchdogAction::MigrationHolding { elapsed_ms: 450 }
    );
    assert_eq!(
        wd.tick(MIGRATION_HOLD_MS - 1, &injector),
        WatchdogAction::MigrationHolding {
            elapsed_ms: MIGRATION_HOLD_MS - 1
        }
    );
    assert_eq!(wd.cleanup_stale_gamepads(3_000, &mut injector), 0);
    assert!(injector.take_events().is_empty());

    // At exactly 600ms without recovery: migration failed -> full release_all_keys!
    let action = wd.tick(MIGRATION_HOLD_MS, &injector);
    match action {
        WatchdogAction::MigrationTimeoutReleased(summary) => {
            assert_eq!(summary.keys_released, 1);
            assert_eq!(summary.gamepads_neutralized, 1);
        }
        other => panic!("expected MigrationTimeoutReleased, got {other:?}"),
    }
    assert_eq!(injector.release_all_count(), 1);
    assert!(!wd.pressed_keys().any_pressed());
    assert_eq!(wd.policy().path_state, PathState::Active);

    // Once back in Active state and > 2000ms silent, stale virtual gamepad is removed.
    assert_eq!(wd.cleanup_stale_gamepads(2_001, &mut injector), 1);
    assert_eq!(injector.removed_gamepads(), vec![1]);
}

// ============================================================================
// 5. Multi-Monitor & Letterbox Precision Coordinate Mapping Tests
// ============================================================================

#[test]
fn coord_map_multi_monitor_negative_offsets_zero_pixel_error() {
    // Realistic 3-monitor heterogeneous DPI setup with negative left AND negative top:
    // - Display 0 (Left-Above): (-1920, -1080) 1920x1080 @ 100%
    // - Display 1 (Primary):    (0, 0)         3840x2160 @ 150%
    // - Display 2 (Right):      (3840, 0)      1920x1080 @ 100%
    // Virtual box: left=-1920, top=-1080, width=7680, height=3240.
    let topology = build_display_topology(vec![
        DisplayRect {
            display_id: 10,
            left: -1920,
            top: -1080,
            width: 1920,
            height: 1080,
            dpi_scale_pct: 100,
            is_primary: false,
        },
        DisplayRect {
            display_id: 20,
            left: 0,
            top: 0,
            width: 3840,
            height: 2160,
            dpi_scale_pct: 150,
            is_primary: true,
        },
        DisplayRect {
            display_id: 30,
            left: 3840,
            top: 0,
            width: 1920,
            height: 1080,
            dpi_scale_pct: 100,
            is_primary: false,
        },
    ]);

    assert_eq!(topology.virtual_left, -1920);
    assert_eq!(topology.virtual_top, -1080);
    assert_eq!(topology.virtual_width, 7680);
    assert_eq!(topology.virtual_height, 3240);

    // 1. Sub-pixel precision (< 0.1 px) on fractional normalized coordinates across all 3 displays.
    let fractions = [0u32, 250_000, 500_000, 750_000, NORM_COORD_MAX];
    for (idx, disp) in topology.displays.iter().enumerate() {
        for &nx in &fractions {
            for &ny in &fractions {
                let norm = NormalizedCoord::new(nx, ny);
                let abs = norm_to_host_abs(&topology, CoordinateTarget::SingleDisplay(idx), norm)
                    .expect("abs coord");
                let win =
                    norm_to_win_virtual(&topology, CoordinateTarget::SingleDisplay(idx), norm)
                        .expect("win virtual coord");
                assert!((0..=65_535).contains(&win.x));
                assert!((0..=65_535).contains(&win.y));

                let reconstructed = win_virtual_to_host_abs(&topology, win).unwrap();
                assert!(
                    (reconstructed.x - abs.x).abs() < 0.1,
                    "X sub-pixel error on display {idx} ({:?}) for norm=({nx},{ny}): got {}, exp {}",
                    disp.display_id,
                    reconstructed.x,
                    abs.x
                );
                assert!(
                    (reconstructed.y - abs.y).abs() < 0.1,
                    "Y sub-pixel error on display {idx} ({:?}) for norm=({nx},{ny}): got {}, exp {}",
                    disp.display_id,
                    reconstructed.y,
                    abs.y
                );
            }
        }
    }

    // 2. Exact 0-pixel error roundtrip for integer desktop pixels across all 3 displays
    //    (including negative left/top coordinates).
    for (idx, disp) in topology.displays.iter().enumerate() {
        let sample_xs = [0u32, 1, disp.width / 4, disp.width / 2, disp.width - 2, disp.width - 1];
        let sample_ys = [0u32, 1, disp.height / 4, disp.height / 2, disp.height - 2, disp.height - 1];
        for &local_x in &sample_xs {
            for &local_y in &sample_ys {
                let norm_x =
                    ((local_x as f64 / (disp.width - 1) as f64) * NORM_COORD_MAX as f64 + 0.5)
                        .floor() as u32;
                let norm_y =
                    ((local_y as f64 / (disp.height - 1) as f64) * NORM_COORD_MAX as f64 + 0.5)
                        .floor() as u32;
                let norm = NormalizedCoord::new(norm_x, norm_y);
                let win =
                    norm_to_win_virtual(&topology, CoordinateTarget::SingleDisplay(idx), norm)
                        .unwrap();
                let reconstructed = win_virtual_to_host_abs(&topology, win).unwrap();
                let expected_px = (disp.left + local_x as i32, disp.top + local_y as i32);
                assert_eq!(
                    reconstructed.rounded_pixel(),
                    expected_px,
                    "expected 0-pixel error on display {idx} at local=({local_x},{local_y})"
                );
            }
        }
    }

    // Verify exact negative corners on Display 0 (-1920, -1080) -> Windows (0, 0).
    let top_left_win = norm_to_win_virtual(
        &topology,
        CoordinateTarget::DisplayById(10),
        NormalizedCoord::new(0, 0),
    )
    .unwrap();
    assert_eq!(top_left_win.x, 0);
    assert_eq!(top_left_win.y, 0);

    // Verify VirtualDesktop target spans (-1920, -1080) to (5759, 2159) -> (0, 0) to (65535, 65535).
    let vd_tl = norm_to_win_virtual(
        &topology,
        CoordinateTarget::VirtualDesktop,
        NormalizedCoord::new(0, 0),
    )
    .unwrap();
    let vd_br = norm_to_win_virtual(
        &topology,
        CoordinateTarget::VirtualDesktop,
        NormalizedCoord::new(NORM_COORD_MAX, NORM_COORD_MAX),
    )
    .unwrap();
    assert_eq!((vd_tl.x, vd_tl.y), (0, 0));
    assert_eq!((vd_br.x, vd_br.y), (65_535, 65_535));
}

#[test]
fn coord_map_letterbox_macos_logical_and_deadband_snapping() {
    // 14" MacBook Pro 2560x1600 (16:10) viewing a 3840x2160 (16:9) Windows desktop.
    // s = min(2560/3840, 1600/2160) = 2/3; scaled = 2560x1440; black bars top/bottom = 80px each.
    let vp = LetterboxViewport::new(2560.0, 1600.0, 3840.0, 2160.0).unwrap();
    assert!((vp.offset_x - 0.0).abs() < 1e-9);
    assert!((vp.offset_y - 80.0).abs() < 1e-9);
    assert!((vp.scaled_w - 2560.0).abs() < 1e-9);
    assert!((vp.scaled_h - 1440.0).abs() < 1e-9);

    assert!(!vp.is_inside_content(1280.0, 20.0)); // inside top black bar
    assert!(vp.is_inside_content(1280.0, 800.0)); // center

    // Top-left of active video content maps to (0, 0); center maps to (500_000, 500_000).
    assert_eq!(vp.map_to_norm(0.0, 80.0), NormalizedCoord::new(0, 0));
    assert_eq!(
        vp.map_to_norm(1280.0, 800.0),
        NormalizedCoord::new(500_000, 500_000)
    );
    assert_eq!(
        vp.map_to_norm(2560.0, 1520.0),
        NormalizedCoord::new(NORM_COORD_MAX, NORM_COORD_MAX)
    );
    // macOS 2x Retina logical NSPoint (640, 400) -> physical (1280, 800) -> (500_000, 500_000).
    assert_eq!(
        vp.map_logical_to_norm(640.0, 400.0, 2.0),
        NormalizedCoord::new(500_000, 500_000)
    );

    // macOS CGDisplayBounds projection (including negative-origin secondary monitor).
    let mac_bounds = MacDisplayBounds::new(-1440.0, 0.0, 1440.0, 900.0);
    let mac_center = norm_to_mac_logical(mac_bounds, NormalizedCoord::new(500_000, 500_000));
    assert!((mac_center.x - (-720.0)).abs() < 1e-9);
    assert!((mac_center.y - 450.0).abs() < 1e-9);

    // Stateful ClientCoordMapper: deadband (< 0.35px), edge snapping (< 0.0015), letterbox dedup.
    let mut mapper = ClientCoordMapper::new(vp);
    let first = mapper.filter_and_map(500.0, 400.0, false, false).unwrap();
    // Sub-0.35px micro-jitter while idle is suppressed.
    assert_eq!(mapper.filter_and_map(500.2, 400.1, false, false), None);
    // Same small move WITH button held (dragging) is NOT suppressed by micro-jitter deadband.
    let drag = mapper.filter_and_map(500.2, 400.1, true, false).unwrap();
    assert_ne!(drag, first);

    // Edge snapping when idle: nx = 2.0 / 2560.0 = 0.00078125 < 0.0015 -> snaps to 0!
    let snapped = mapper.filter_and_map(2.0, 800.0, false, false).unwrap();
    assert_eq!(snapped.norm_x, 0);

    // Edge snapping disabled when dragging: exact sub-edge coordinate preserved!
    let exact_drag = mapper.filter_and_map(2.0, 800.0, true, false).unwrap();
    assert_eq!(exact_drag.norm_x, 781);

    // Moving further inside top black bar produces identical clamped y=0 -> deduplicated!
    let bar1 = mapper.filter_and_map(1000.0, 40.0, false, false).unwrap();
    assert_eq!(bar1.norm_y, 0);
    assert_eq!(mapper.filter_and_map(1000.0, 10.0, false, false), None);
    // Button state change at identical clamped position is still emitted!
    assert_eq!(
        mapper.filter_and_map(1000.0, 10.0, true, true),
        Some(bar1)
    );
}

// ============================================================================
// 6. Gate B Regression Tests (ModifierRemapper, Redundancy, Watchdog)
// ============================================================================

#[test]
fn modifier_remapper_both_triggers_plus_tab_and_duplicate_keydown_no_stuck_key() {
    // 1. Holding BOTH Left Cmd + Right Cmd and pressing Tab under Mac->Win CmdToAltSwap
    //    must emit all 5 transitions without dropping Tab!
    let mut mac_to_win =
        ModifierRemapper::new(ModifierMappingProfile::CmdToAltSwap, RemapDirection::MacToWin);
    assert_eq!(
        mac_to_win.process_key(hid::LEFT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    assert_eq!(
        mac_to_win.process_key(hid::RIGHT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::RIGHT_CONTROL, true)]
    );
    assert_eq!(
        mac_to_win.process_key(hid::TAB, true).as_slice(),
        &[
            KeyTransition::new(hid::LEFT_CONTROL, false),
            KeyTransition::new(hid::LEFT_ALT, true),
            KeyTransition::new(hid::RIGHT_CONTROL, false),
            KeyTransition::new(hid::RIGHT_ALT, true),
            KeyTransition::new(hid::TAB, true),
        ]
    );

    // 2. Duplicate KeyDown on LEFT_GUI while switcher is engaged must NOT overwrite
    //    `held_modifier_emitted` with LEFT_CONTROL (prevents stuck LEFT_ALT leak).
    assert_eq!(
        mac_to_win.process_key(hid::LEFT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, true)]
    );
    assert_eq!(
        mac_to_win.process_key(hid::LEFT_GUI, false).as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, false)]
    );
    assert_eq!(
        mac_to_win.process_key(hid::RIGHT_GUI, false).as_slice(),
        &[KeyTransition::new(hid::RIGHT_ALT, false)]
    );

    // 3. Same 5-transition check for Win->Mac (Left Alt + Right Alt + Tab).
    let mut win_to_mac =
        ModifierRemapper::new(ModifierMappingProfile::CmdToAltSwap, RemapDirection::WinToMac);
    assert_eq!(
        win_to_mac.process_key(hid::LEFT_ALT, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, true)]
    );
    assert_eq!(
        win_to_mac.process_key(hid::RIGHT_ALT, true).as_slice(),
        &[KeyTransition::new(hid::RIGHT_ALT, true)]
    );
    assert_eq!(
        win_to_mac.process_key(hid::TAB, true).as_slice(),
        &[
            KeyTransition::new(hid::LEFT_ALT, false),
            KeyTransition::new(hid::LEFT_GUI, true),
            KeyTransition::new(hid::RIGHT_ALT, false),
            KeyTransition::new(hid::RIGHT_GUI, true),
            KeyTransition::new(hid::TAB, true),
        ]
    );

    // 4. Duplicate KeyDown after mid-hold `set_profile()` preserves originally emitted key.
    let mut hot =
        ModifierRemapper::new(ModifierMappingProfile::ProductivitySwap, RemapDirection::MacToWin);
    assert_eq!(
        hot.process_key(hid::LEFT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    hot.set_profile(ModifierMappingProfile::RawGamePassthrough);
    // Repeat KeyDown while still held must keep LEFT_CONTROL, not switch to LEFT_GUI.
    assert_eq!(
        hot.process_key(hid::LEFT_GUI, true).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    assert_eq!(
        hot.process_key(hid::LEFT_GUI, false).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, false)]
    );
}

#[test]
fn redundancy_wraparound_stale_mouse_mask_and_corrupt_buffers() {
    // 1. Stale out-of-order UDP packet must NOT overwrite newer `last_mouse_btn_mask`.
    let mut packer = InputRedundancyPacker::new(PathProfile::Lan { fec_ratio_pct: 0 });
    let mut receiver = InputRedundancyReceiver::new();

    packer
        .push_event(DiscreteEventKind::MouseBtnDown, 0, 0)
        .unwrap();
    let mut pkt1 = [0u8; 64];
    let len1 = packer.pack_batch(&mut pkt1).unwrap(); // seq=1, mask=0x01

    packer
        .push_event(DiscreteEventKind::MouseBtnUp, 0, 0)
        .unwrap();
    let mut pkt2 = [0u8; 64];
    let len2 = packer.pack_batch(&mut pkt2).unwrap(); // seq=2, mask=0x00

    packer.push_event(DiscreteEventKind::KeyDown, hid::W.0, 0).unwrap();
    let mut pkt3 = [0u8; 64];
    let len3 = packer.pack_batch(&mut pkt3).unwrap(); // seq=3, mask=0x00

    // Deliver pkt3 first (recovers seq=1,2,3; sets last_applied=3 and last_mouse_btn_mask=0x00).
    let d3 = receiver.process_batch(&pkt3[..len3]).unwrap();
    assert_eq!(d3.len(), 3);
    assert_eq!(receiver.last_applied_event_seq(), 3);
    assert_eq!(receiver.last_mouse_btn_mask(), 0x00);

    // Delayed out-of-order pkt1 (only seq=1, mask=0x01) arrives late:
    // MUST NOT roll back `last_mouse_btn_mask` to 0x01!
    let d_stale = receiver.process_batch(&pkt1[..len1]).unwrap();
    assert!(d_stale.is_empty());
    assert_eq!(receiver.last_mouse_btn_mask(), 0x00);

    // Also verify pkt2 (seq=1,2 < 3) does not overwrite if mask were different.
    let d_stale2 = receiver.process_batch(&pkt2[..len2]).unwrap();
    assert!(d_stale2.is_empty());
    assert_eq!(receiver.last_mouse_btn_mask(), 0x00);

    // Empty state-sync packet (total == 0) with updated mask is accepted.
    let mut sync_pkt = [0u8; 4];
    encode_batch_header(
        &InputBatchHeader {
            current_count: 0,
            redundant_count: 0,
            mouse_btn_mask: 0x02,
            reserved: 0,
        },
        &mut sync_pkt,
    )
    .unwrap();
    receiver.process_batch(&sync_pkt).unwrap();
    assert_eq!(receiver.last_mouse_btn_mask(), 0x02);

    // Retransmission carrying `seq == last_applied_event_seq` (pkt3, mask=0x00) updates mask.
    receiver.process_batch(&pkt3[..len3]).unwrap();
    assert_eq!(receiver.last_mouse_btn_mask(), 0x00);

    // 2. `u32::MAX -> 0 -> 1` wrap-around in `InputRedundancyReceiver`.
    let mut wrap_rx = InputRedundancyReceiver::new();
    // Establish initial state near wrap boundary: batch 1 delivers seq = u32::MAX - 1.
    // Note: from initial last_applied=0, advance via two steps to stay inside the 2^31 window:
    // step A: seq = 0x7FFF_FFFE, step B: seq = u32::MAX - 1.
    let build_raw_batch = |events: &[DiscreteInputEvent], cur: u8, red: u8| -> Vec<u8> {
        let mut buf = vec![0u8; 4 + events.len() * 8];
        encode_batch_header(
            &InputBatchHeader {
                current_count: cur,
                redundant_count: red,
                mouse_btn_mask: 0,
                reserved: 0,
            },
            &mut buf[..4],
        )
        .unwrap();
        for (i, ev) in events.iter().enumerate() {
            encode_discrete_event(ev, &mut buf[4 + i * 8..4 + (i + 1) * 8]).unwrap();
        }
        buf
    };

    // Advance into the wrap boundary via steps strictly < 2^31 (RFC 1982 window).
    for target_seq in [0x6000_0000u32, 0xC000_0000u32, u32::MAX - 1] {
        let step = build_raw_batch(
            &[DiscreteInputEvent {
                event_seq: target_seq,
                kind: DiscreteEventKind::KeyDown as u8,
                code: hid::A.0,
                value: 0,
            }],
            1,
            0,
        );
        wrap_rx.process_batch(&step).unwrap();
        assert_eq!(wrap_rx.last_applied_event_seq(), target_seq);
    }

    // Now simulate packet carrying current seq=1 with redundant [u32::MAX, 0] across wrap boundary!
    let wrap_pkt = build_raw_batch(
        &[
            DiscreteInputEvent {
                event_seq: 1,
                kind: DiscreteEventKind::KeyUp as u8,
                code: hid::B.0,
                value: 0,
            },
            DiscreteInputEvent {
                event_seq: u32::MAX,
                kind: DiscreteEventKind::KeyDown as u8,
                code: hid::B.0,
                value: 0,
            },
            DiscreteInputEvent {
                event_seq: 0,
                kind: DiscreteEventKind::KeyDown as u8,
                code: hid::C.0,
                value: 0,
            },
        ],
        1,
        2,
    );
    let wrapped = wrap_rx.process_batch(&wrap_pkt).unwrap();
    let seqs: Vec<u32> = wrapped.events().iter().map(|e| e.event_seq).collect();
    assert_eq!(seqs, vec![u32::MAX, 0, 1]);
    assert_eq!(wrap_rx.last_applied_event_seq(), 1);
    assert_eq!(wrapped.recovered_count(), 2);

    // 3. Corrupt / truncated buffers: 0-byte buffer and `total > MAX_BATCH_EVENTS`.
    assert_eq!(
        wrap_rx.process_batch(&[]).unwrap_err(),
        RedundancyError::TruncatedPacket {
            expected: 4,
            actual: 0
        }
    );
    let mut too_many = [0u8; 4];
    encode_batch_header(
        &InputBatchHeader {
            current_count: 40,
            redundant_count: 30,
            mouse_btn_mask: 0,
            reserved: 0,
        },
        &mut too_many,
    )
    .unwrap();
    assert_eq!(
        wrap_rx.process_batch(&too_many).unwrap_err(),
        RedundancyError::TooManyEvents {
            count: 70,
            max: MAX_BATCH_EVENTS
        }
    );
}

#[test]
fn watchdog_migration_timeout_expires_with_neutral_gamepad_and_unblocks_cleanup() {
    let mut injector = RecordingInjector::default();
    let mut wd = InputWatchdog::new(InputWatchdogPolicy::default(), 0);

    // Connect a neutral virtual gamepad (all buttons/triggers/sticks zero -> no held input).
    wd.on_gamepad_state(
        GamepadState {
            slot_index: 0,
            profile_hint: 0,
            buttons: 0,
            left_trigger: 0,
            right_trigger: 0,
            left_stick_x: 0,
            left_stick_y: 0,
            right_stick_x: 0,
            right_stick_y: 0,
            report_seq: 1,
            battery_level: 100,
            flags: 1,
        },
        0,
    );
    assert!(!wd.has_held_input());

    // Enter PathMigrating at t=100ms; migration never recovers.
    wd.set_path_state(PathState::PathMigrating, 100);

    // At t=699ms (599ms since migration start): still migrating, gamepad cleanup remains paused.
    assert_eq!(wd.tick(699, &injector), WatchdogAction::Idle);
    assert_eq!(wd.policy().path_state, PathState::PathMigrating);
    assert_eq!(wd.cleanup_stale_gamepads(3_000, &mut injector), 0);

    // At t=700ms (600ms since migration start): migration hold MUST expire back to Active
    // even with no held input, without spurious `release_all_keys()`.
    assert_eq!(wd.tick(700, &injector), WatchdogAction::Idle);
    assert_eq!(wd.policy().path_state, PathState::Active);
    assert_eq!(injector.release_all_count(), 0);

    // Now that migration hold has expired, `cleanup_stale_gamepads()` unplugs slot 0!
    assert_eq!(wd.cleanup_stale_gamepads(2_001, &mut injector), 1);
    assert_eq!(injector.removed_gamepads(), vec![0]);
}

// ============================================================================
// 5. V014-B1 macOS -> Windows Full Keyboard Translator & WinKeyMapping Tests
// ============================================================================

#[test]
fn hid_to_win_key_covers_f1_to_f24_arrows_nav_pause_and_modifiers() {
    use zb_input::{hid_to_win_key, WinKeyMapping};

    // F1..=F12 use hardware scancodes with KEYEVENTF_SCANCODE.
    let f_keys = [
        (hid::F1, 0x70, 0x3B),
        (hid::F2, 0x71, 0x3C),
        (hid::F3, 0x72, 0x3D),
        (hid::F4, 0x73, 0x3E),
        (hid::F5, 0x74, 0x3F),
        (hid::F6, 0x75, 0x40),
        (hid::F7, 0x76, 0x41),
        (hid::F8, 0x77, 0x42),
        (hid::F9, 0x78, 0x43),
        (hid::F10, 0x79, 0x44),
        (hid::F11, 0x7A, 0x57),
        (hid::F12, 0x7B, 0x58),
    ];
    for (k, vk, scan) in f_keys {
        assert_eq!(
            hid_to_win_key(k),
            Some(WinKeyMapping::scancode(vk, scan, false))
        );
    }

    // F24 scancode is Set-1 0x76 (not 0x6F), dispatched via VK.
    assert_eq!(
        hid_to_win_key(hid::F24),
        Some(WinKeyMapping::virtual_key(0x87, 0x76, false))
    );
    // Pause dispatches via VK_PAUSE without truncating E1 1D to LCtrl.
    assert_eq!(
        hid_to_win_key(hid::PAUSE),
        Some(WinKeyMapping::virtual_key(0x13, 0x45, false))
    );
    // Arrows, Home/End/PgUp/PgDn/Delete, Win keys all use extended scancodes.
    for (k, vk, scan) in [
        (hid::HOME, 0x24, 0x47),
        (hid::PAGE_UP, 0x21, 0x49),
        (hid::DELETE, 0x2E, 0x53),
        (hid::END, 0x23, 0x4F),
        (hid::PAGE_DOWN, 0x22, 0x51),
        (hid::ARROW_RIGHT, 0x27, 0x4D),
        (hid::ARROW_LEFT, 0x25, 0x4B),
        (hid::ARROW_DOWN, 0x28, 0x50),
        (hid::ARROW_UP, 0x26, 0x48),
        (hid::LEFT_GUI, 0x5B, 0x5B),
        (hid::RIGHT_GUI, 0x5C, 0x5C),
    ] {
        assert_eq!(
            hid_to_win_key(k),
            Some(WinKeyMapping::scancode(vk, scan, true))
        );
    }
    // Esc, Backspace, Tab use normal scancodes.
    assert_eq!(
        hid_to_win_key(hid::ESCAPE),
        Some(WinKeyMapping::scancode(0x1B, 0x01, false))
    );
    assert_eq!(
        hid_to_win_key(hid::BACKSPACE),
        Some(WinKeyMapping::scancode(0x08, 0x0E, false))
    );
    assert_eq!(
        hid_to_win_key(hid::TAB),
        Some(WinKeyMapping::scancode(0x09, 0x0F, false))
    );
}

#[test]
fn mac_to_win_translator_handles_shortcuts_fn_pairs_repeat_capslock_and_lifo_release() {
    use zb_input::{mac_flags, reconcile_caps_lock_state, KeyboardInputTranslator};

    let mut tr = KeyboardInputTranslator::new(
        ModifierMappingProfile::CmdToAltSwap,
        RemapDirection::MacToWin,
        false,
    );

    // 1. Cmd+C -> LCtrl+C, Ctrl+R -> LWin+R (Win Run dialog), Option+F4 -> LAlt+F4.
    assert_eq!(
        tr.process_mac_flags_changed(0x37, mac_flags::COMMAND | mac_flags::DEV_LCMD)
            .as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x08, true, false).as_slice(),
        &[KeyTransition::new(hid::C, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x08, false, false).as_slice(),
        &[KeyTransition::new(hid::C, false)]
    );
    assert_eq!(
        tr.process_mac_flags_changed(0x37, 0).as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, false)]
    );

    // Physical macOS LCtrl (0x3B) maps to Windows LWin (0xE3).
    // Test Cocoa-only fallback (e.g. BT keyboard with lower 16 device bits = 0).
    assert_eq!(
        tr.process_mac_flags_changed(0x3B, mac_flags::CONTROL).as_slice(),
        &[KeyTransition::new(hid::LEFT_GUI, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x0F, true, false).as_slice(),
        &[KeyTransition::new(hid::R, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x0F, false, false).as_slice(),
        &[KeyTransition::new(hid::R, false)]
    );
    assert_eq!(
        tr.process_mac_flags_changed(0x3B, 0).as_slice(),
        &[KeyTransition::new(hid::LEFT_GUI, false)]
    );

    // Option + F4 -> LAlt + F4.
    assert_eq!(
        tr.process_mac_flags_changed(0x3A, mac_flags::OPTION | mac_flags::DEV_LALT)
            .as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x76, true, false).as_slice(),
        &[KeyTransition::new(hid::F4, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x76, false, false).as_slice(),
        &[KeyTransition::new(hid::F4, false)]
    );
    assert_eq!(
        tr.process_mac_flags_changed(0x3A, 0).as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, false)]
    );

    // 2. Overlapping LOption + LCmd + Tab must NOT drop LAlt while LOption is still held.
    assert_eq!(
        tr.process_mac_flags_changed(0x3A, mac_flags::OPTION | mac_flags::DEV_LALT)
            .as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, true)]
    );
    assert_eq!(
        tr.process_mac_flags_changed(
            0x37,
            mac_flags::OPTION | mac_flags::DEV_LALT | mac_flags::COMMAND | mac_flags::DEV_LCMD
        )
        .as_slice(),
        &[KeyTransition::new(hid::LEFT_CONTROL, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x30, true, false).as_slice(),
        &[
            KeyTransition::new(hid::LEFT_CONTROL, false),
            KeyTransition::new(hid::TAB, true),
        ]
    );
    assert_eq!(
        tr.process_mac_key(0x30, false, false).as_slice(),
        &[KeyTransition::new(hid::TAB, false)]
    );
    // Releasing LCmd while LOption stays held keeps LAlt down.
    assert_eq!(
        tr.process_mac_flags_changed(0x37, mac_flags::OPTION | mac_flags::DEV_LALT)
            .as_slice(),
        &[]
    );
    // Releasing LOption finally releases LAlt.
    assert_eq!(
        tr.process_mac_flags_changed(0x3A, 0).as_slice(),
        &[KeyTransition::new(hid::LEFT_ALT, false)]
    );

    // 3. MacBook Fn-pair release mismatch: keyDown(Home 0x73), user releases Fn early -> keyUp(Left 0x7B).
    assert_eq!(
        tr.process_mac_key(0x73, true, false).as_slice(),
        &[KeyTransition::new(hid::HOME, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x7B, false, false).as_slice(),
        &[KeyTransition::new(hid::HOME, false)]
    );
    assert!(!tr.has_held_keys());

    // Same for Fn+Backspace (Delete 0x75 down -> Backspace 0x33 up).
    assert_eq!(
        tr.process_mac_key(0x75, true, false).as_slice(),
        &[KeyTransition::new(hid::DELETE, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x33, false, false).as_slice(),
        &[KeyTransition::new(hid::DELETE, false)]
    );
    assert!(!tr.has_held_keys());

    // 4. Long-press key repeat forwards regular keys (e.g. Backspace, ArrowLeft), suppresses modifiers.
    assert_eq!(
        tr.process_mac_key(0x33, true, false).as_slice(),
        &[KeyTransition::new(hid::BACKSPACE, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x33, true, true).as_slice(),
        &[KeyTransition::new(hid::BACKSPACE, true)]
    );
    assert_eq!(
        tr.process_mac_key(0x37, true, true).as_slice(),
        &[]
    );
    assert_eq!(
        tr.process_mac_key(0x33, false, false).as_slice(),
        &[KeyTransition::new(hid::BACKSPACE, false)]
    );

    // 5. CapsLock toggle + host reconciliation helper.
    assert_eq!(
        tr.process_mac_flags_changed(0x39, mac_flags::CAPS_LOCK)
            .as_slice(),
        &[
            KeyTransition::new(hid::CAPS_LOCK, true),
            KeyTransition::new(hid::CAPS_LOCK, false),
        ]
    );
    assert!(tr.is_caps_lock_on());
    assert_eq!(reconcile_caps_lock_state(true, true), None);
    assert_eq!(
        reconcile_caps_lock_state(true, false),
        Some([
            KeyTransition::new(hid::CAPS_LOCK, true),
            KeyTransition::new(hid::CAPS_LOCK, false),
        ])
    );

    // 6. Ordered LIFO release_all_held releases non-modifiers BEFORE remapped modifiers.
    let _ = tr.process_mac_flags_changed(
        0x37,
        mac_flags::CAPS_LOCK | mac_flags::COMMAND | mac_flags::DEV_LCMD,
    );
    let _ = tr.process_mac_key(0x00, true, false); // A
    let _ = tr.process_mac_key(0x35, true, false); // Escape
    assert_eq!(
        tr.release_all_held().as_slice(),
        &[
            KeyTransition::new(hid::ESCAPE, false),
            KeyTransition::new(hid::A, false),
            KeyTransition::new(hid::LEFT_CONTROL, false),
        ]
    );
    assert!(!tr.has_held_keys());
}
