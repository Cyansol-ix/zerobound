use zb_input::{
    compress_cursor_shape, compute_cursor_shape_id, cursor_shape_hash16, decode_cursor_state_packet,
    decode_cursor_shape_def_frame, decode_gamepad_state, decompress_cursor_shape,
    encode_cursor_shape_def_frame, encode_cursor_state_packet, encode_gamepad_state, hid,
    normalize_stick_pair, remap_switch_ab_xy, split_cursor_shape_chunks, ArrivalJitterSmoother,
    ButtonBehavior, ButtonTrigger, CachedCursorShape, CursorCacheError, CursorChunkReassembler,
    CursorPixelFormat, CursorShapeCache, CursorShapeTransport, CursorStateFlags, CursorStatePacket,
    CursorStateWireFrame, EscapeChordDetector, EscapeChordState, GamepadButtons, GamepadError,
    GamepadFlags, GamepadNormalizer, GamepadProcessResult, GamepadProfileHint, GamepadReportRate,
    GamepadRumbleEvent, GamepadRumbleRouter, GamepadSlotConfig, GamepadState, HidKeyCode,
    HostCursorEmit, HostCursorSample, HostCursorSync, HudControl, HudControlKind, HudLayoutProfile,
    HudRuntimeEngine, InputEvent, MacroStep, MouseCoalesceRate, MouseDeltaCoalescer,
    MousePointerMode, PressedKeysBitset, RelativeHeuristicSample, RelativeMouseHeuristic,
    SoftwareCursorEvalInput, SoftwareCursorFallbackReason, SoftwareCursorPolicy, StickCurveConfig,
    StickResponseCurve, TouchAction, TouchArbitrator, TouchArbitratorConfig, TouchInteractionMode,
    TouchPhase, TouchPointerEvent, TouchSurfaceSpec, TrackpadTwoFingerMode, CURSOR_CACHE_CAPACITY, CURSOR_STATE_FRAME_WIRE_BYTES, CURSOR_STATE_PACKET_WIRE_BYTES,
    GAMEPAD_RUMBLE_WIRE_BYTES, GAMEPAD_STATE_WIRE_BYTES, MOUSE_BTN_LEFT, MOUSE_BTN_RIGHT,
};

fn make_rgba_cursor(w: u16, h: u16, seed: u8) -> Vec<u8> {
    let len = usize::from(w) * usize::from(h) * 4;
    let mut data = vec![0u8; len];
    for (i, b) in data.iter_mut().enumerate() {
        *b = seed.wrapping_add((i % 251) as u8);
    }
    data
}

fn make_incompressible_rgba(w: u16, h: u16) -> Vec<u8> {
    let len = usize::from(w) * usize::from(h) * 4;
    let mut data = vec![0u8; len];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    for chunk in data.chunks_mut(8) {
        // SplitMix64 deterministic high-entropy stream so LZ4 stays > 1 KB.
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let bytes = z.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    data
}

// ============================================================================
// 1. Hardware Cursor Shape Hash Cache, LZ4 Wire Codec & Software Fallback Tests
// ============================================================================

#[test]
fn cursor_cache_64_slot_lru_eviction_and_blake3_dedup() {
    let mut cache = CursorShapeCache::new();
    assert_eq!(cache.capacity(), CURSOR_CACHE_CAPACITY);
    assert_eq!(cache.capacity(), 64);

    let mut ids = Vec::with_capacity(65);
    for i in 0..64u8 {
        let pixels = make_rgba_cursor(16, 16, i);
        let id = compute_cursor_shape_id(CursorPixelFormat::Rgba8888Premul, 16, 16, 0, 0, &pixels);
        ids.push(id);
        let evicted = cache.insert(CachedCursorShape {
            shape_id: id,
            format: CursorPixelFormat::Rgba8888Premul,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            raw_pixels: pixels,
        });
        assert!(evicted.is_none(), "no eviction before capacity 64 is filled");
    }
    assert_eq!(cache.len(), 64);

    // Touch slot 0 so it becomes MRU; slot 1 is now the LRU victim.
    assert!(cache.get(&ids[0]).is_some());

    // Inserting 65th unique shape must evict slot 1 and retain slot 0.
    let pixels_65 = make_rgba_cursor(16, 16, 200);
    let id_65 =
        compute_cursor_shape_id(CursorPixelFormat::Rgba8888Premul, 16, 16, 0, 0, &pixels_65);
    let evicted = cache.insert(CachedCursorShape {
        shape_id: id_65,
        format: CursorPixelFormat::Rgba8888Premul,
        width: 16,
        height: 16,
        hotspot_x: 0,
        hotspot_y: 0,
        raw_pixels: pixels_65,
    });
    assert_eq!(evicted, Some(ids[1]));
    assert_eq!(cache.len(), 64);
    assert!(cache.contains(&ids[0]));
    assert!(!cache.contains(&ids[1]));
    assert!(cache.contains(&id_65));

    // Verify HostCursorSync emits ShapeAndState on miss, then compact 34B StateOnly on hit.
    let mut host_sync = HostCursorSync::new();
    let arrow = vec![0xFFu8; 32 * 32 * 4]; // highly compressible 32x32 RGBA
    let first = host_sync
        .process_sample(HostCursorSample {
            format: CursorPixelFormat::Rgba8888Premul,
            width: 32,
            height: 32,
            hotspot_x: 1,
            hotspot_y: 1,
            raw_pixels: &arrow,
            norm_x: 500_000,
            norm_y: 250_000,
            pos_x: 960,
            pos_y: 270,
            display_index: 0,
            visible: true,
            relative_mode: false,
            fallback_input: SoftwareCursorEvalInput::default(),
        })
        .expect("first miss succeeds");

    let expected_id =
        compute_cursor_shape_id(CursorPixelFormat::Rgba8888Premul, 32, 32, 1, 1, &arrow);
    assert_eq!(
        cursor_shape_hash16(&expected_id),
        u16::from_le_bytes([expected_id[0], expected_id[1]])
    );

    match first {
        HostCursorEmit::ShapeAndState {
            frame,
            shape_def,
            transport,
            ..
        } => {
            assert_eq!(frame.state.shape_id, expected_id);
            assert_eq!(shape_def.shape_id, expected_id);
            assert!(matches!(transport, CursorShapeTransport::Channel0x03Chunks(_)));
            // Verify 34-byte compact wire frame roundtrip.
            let mut wire = [0u8; CURSOR_STATE_FRAME_WIRE_BYTES];
            assert_eq!(frame.encode(&mut wire).unwrap(), 34);
            let decoded = CursorStateWireFrame::decode(&wire).unwrap();
            assert_eq!(decoded, frame);
        }
        other => panic!("expected ShapeAndState on cache miss, got {other:?}"),
    }

    // Second update with identical shape -> cache hit -> ONLY compact state packet emitted.
    let second = host_sync
        .process_sample(HostCursorSample {
            format: CursorPixelFormat::Rgba8888Premul,
            width: 32,
            height: 32,
            hotspot_x: 1,
            hotspot_y: 1,
            raw_pixels: &arrow,
            norm_x: 510_000,
            norm_y: 260_000,
            pos_x: 980,
            pos_y: 280,
            display_index: 0,
            visible: true,
            relative_mode: false,
            fallback_input: SoftwareCursorEvalInput::default(),
        })
        .expect("cache hit succeeds");

    match second {
        HostCursorEmit::StateOnly { frame, .. } => {
            assert_eq!(frame.state.shape_id, expected_id);
            assert_ne!(frame.state.flags & CursorStateFlags::SHAPE_CACHED.bits(), 0);
            let mut pkt_buf = [0u8; CURSOR_STATE_PACKET_WIRE_BYTES];
            encode_cursor_state_packet(&frame.state, &mut pkt_buf).unwrap();
            let decoded_pkt: CursorStatePacket = decode_cursor_state_packet(&pkt_buf).unwrap();
            assert_eq!(decoded_pkt, frame.state);
        }
        other => panic!("expected StateOnly on cache hit, got {other:?}"),
    }
}

#[test]
fn cursor_lz4_roundtrip_chunks_reliable_and_bomb_rejection() {
    // 1. Monochrome1bpp roundtrip (32x32 -> 4B * 32 * 2 = 256 bytes).
    let mono = vec![0xA5u8; 32 / 8 * 32 * 2];
    let mono_def =
        compress_cursor_shape(CursorPixelFormat::Monochrome1bpp, 32, 32, 4, 4, &mono).unwrap();
    let mono_out = decompress_cursor_shape(&mono_def).unwrap();
    assert_eq!(mono_out, mono);

    // 2. Large high-entropy 64x64 cursor -> split into multiple <= 1 KB chunks, reassemble out-of-order.
    let raw_64 = make_incompressible_rgba(64, 64);
    let def_64 =
        compress_cursor_shape(CursorPixelFormat::MaskedColor32, 64, 64, 16, 16, &raw_64).unwrap();
    let chunks = split_cursor_shape_chunks(&def_64, 100, 200, 42).unwrap();
    assert!(chunks.len() > 2, "high-entropy 64x64 should span multiple <=1KB chunks");
    for ch in &chunks {
        let wire = ch.encode();
        assert!(wire.len() <= 1024, "every 0x03 chunk must stay <= 1 KB");
    }

    let mut reassembler = CursorChunkReassembler::new();
    let mut completed = None;
    // Feed in reverse order to prove out-of-order reassembly.
    for ch in chunks.into_iter().rev() {
        let wire = ch.encode();
        let decoded_ch = zb_input::CursorShapeChunk::decode(&wire).unwrap();
        if let Some(entry) = reassembler.push_chunk(decoded_ch).unwrap() {
            completed = Some(entry);
        }
    }
    let reassembled = completed.expect("reassembler must emit completed shape");
    assert_eq!(reassembled.shape_id, def_64.shape_id);
    assert_eq!(reassembled.raw_pixels, raw_64);

    // 3. Reliable 0x04 framing roundtrip.
    let framed = encode_cursor_shape_def_frame(&def_64).unwrap();
    let unframed = decode_cursor_shape_def_frame(&framed).unwrap();
    assert_eq!(decompress_cursor_shape(&unframed).unwrap(), raw_64);

    // 4. Decompression bomb attack: forge prepended uncompressed length = 128 MiB.
    let mut bomb = mono_def.clone();
    bomb.pixel_data[0..4].copy_from_slice(&(128u32 * 1024 * 1024).to_le_bytes());
    let bomb_err = decompress_cursor_shape(&bomb).unwrap_err();
    assert!(
        matches!(bomb_err, CursorCacheError::DecompressionBomb { .. }),
        "expected DecompressionBomb, got {bomb_err:?}"
    );

    // 5. Reject dimensions > 256x256 and forged shape_id.
    assert!(matches!(
        compress_cursor_shape(CursorPixelFormat::Rgba8888Premul, 257, 32, 0, 0, &[]),
        Err(CursorCacheError::InvalidDimensions { .. })
    ));
    let mut tampered = mono_def.clone();
    tampered.shape_id[0] ^= 0xFF;
    assert_eq!(
        decompress_cursor_shape(&tampered).unwrap_err(),
        CursorCacheError::ShapeIdMismatch
    );
}

#[test]
fn software_cursor_fallback_policy_all_three_conditions() {
    let mut policy = SoftwareCursorPolicy::new();

    // 1. Secure desktop error requires >= 2 consecutive failed GetFramePointerShape frames.
    let d1 = policy.evaluate(SoftwareCursorEvalInput {
        in_secure_desktop: true,
        pointer_shape_query_failed: true,
        os_cursor_visible: true,
        ..Default::default()
    });
    assert!(!d1.show_cursor_in_video);
    assert_eq!(d1.reason, SoftwareCursorFallbackReason::None);

    let d2 = policy.evaluate(SoftwareCursorEvalInput {
        in_secure_desktop: true,
        pointer_shape_query_failed: true,
        os_cursor_visible: true,
        ..Default::default()
    });
    assert!(d2.show_cursor_in_video);
    assert!(d2.hide_client_local_cursor);
    assert_eq!(d2.reason, SoftwareCursorFallbackReason::SecureDesktopErrorFallback);

    // 2. Game custom cursor (fullscreen exclusive + hidden OS cursor + NOT relative mode).
    let d_game = policy.evaluate(SoftwareCursorEvalInput {
        fullscreen_exclusive_app: true,
        os_cursor_visible: false,
        relative_mouse_active: false,
        ..Default::default()
    });
    assert!(!d_game.show_cursor_in_video);
    assert!(d_game.hide_client_local_cursor);
    assert_eq!(d_game.reason, SoftwareCursorFallbackReason::GameCustomCursor);

    // 3. Diagnostic recording always forces cursor into video and hides client local cursor.
    let d_rec = policy.evaluate(SoftwareCursorEvalInput {
        diagnostic_recording: true,
        os_cursor_visible: true,
        ..Default::default()
    });
    assert!(d_rec.show_cursor_in_video);
    assert!(d_rec.hide_client_local_cursor);
    assert_eq!(d_rec.reason, SoftwareCursorFallbackReason::DiagnosticRecording);
}

// ============================================================================
// 2. FPS Relative Mouse Heuristic, Escape Chord, Coalescer & Smoother Tests
// ============================================================================

#[test]
fn relative_mouse_heuristic_50ms_debounce_warp_detection_and_exit() {
    let mut h = RelativeMouseHeuristic::new();
    let center = (960, 540);

    // Single signal (hidden only) must NOT enter Relative mode even after 100 ms.
    for t in (0..=120).step_by(20) {
        let r = h.evaluate(RelativeHeuristicSample {
            now_ms: t,
            cursor_visible: false,
            clip_rect_size: None,
            clip_locked_to_window: false,
            cursor_pos: (500, 500),
            window_center: center,
            had_remote_mouse_input: false,
        });
        assert_eq!(r.mode, MousePointerMode::Absolute);
    }

    // Hard trigger (hidden + warp-to-center):
    // Remote input moves cursor > 10 px from center at t=200, game warps back to center at t=208 (<= 16 ms).
    let _ = h.evaluate(RelativeHeuristicSample {
        now_ms: 200,
        cursor_visible: false,
        clip_rect_size: None,
        clip_locked_to_window: false,
        cursor_pos: (990, 540), // 30px away from center
        window_center: center,
        had_remote_mouse_input: true,
    });
    let r_warp = h.evaluate(RelativeHeuristicSample {
        now_ms: 208,
        cursor_visible: false,
        clip_rect_size: None,
        clip_locked_to_window: false,
        cursor_pos: (962, 539), // within <= 4px of center
        window_center: center,
        had_remote_mouse_input: false,
    });
    assert!(r_warp.signals.cursor_hidden && r_warp.signals.warp_to_center);
    assert_eq!(r_warp.mode, MousePointerMode::Absolute, "must hold >= 50 ms");

    // At t=257 (49 ms sustained) -> still Absolute.
    let r_49 = h.evaluate(RelativeHeuristicSample {
        now_ms: 257,
        cursor_visible: false,
        clip_rect_size: None,
        clip_locked_to_window: false,
        cursor_pos: center,
        window_center: center,
        had_remote_mouse_input: false,
    });
    assert_eq!(r_49.mode, MousePointerMode::Absolute);

    // At t=258 (50 ms sustained) -> enters Relative!
    let r_50 = h.evaluate(RelativeHeuristicSample {
        now_ms: 258,
        cursor_visible: false,
        clip_rect_size: None,
        clip_locked_to_window: false,
        cursor_pos: center,
        window_center: center,
        had_remote_mouse_input: false,
    });
    assert_eq!(r_50.mode, MousePointerMode::Relative);
    assert!(r_50.transitioned);

    // Opening game menu makes cursor visible -> immediate exit back to Absolute.
    let r_menu = h.evaluate(RelativeHeuristicSample {
        now_ms: 265,
        cursor_visible: true,
        clip_rect_size: Some((2, 2)),
        clip_locked_to_window: true,
        cursor_pos: center,
        window_center: center,
        had_remote_mouse_input: false,
    });
    assert_eq!(r_menu.mode, MousePointerMode::Absolute);
    assert!(r_menu.transitioned);
}

#[test]
fn escape_chord_800ms_and_extra_key_rejection() {
    let mut det = EscapeChordDetector::new();
    let mut keys = PressedKeysBitset::new();
    keys.set(hid::LEFT_CONTROL.0, true);
    keys.set(hid::LEFT_ALT.0, true);
    keys.set(hid::LEFT_SHIFT.0, true);

    assert_eq!(det.update(&keys, 1_000), EscapeChordState::Holding { elapsed_ms: 0 });
    assert_eq!(det.update(&keys, 1_799), EscapeChordState::Holding { elapsed_ms: 799 });
    assert_eq!(det.update(&keys, 1_800), EscapeChordState::Triggered);
    assert_eq!(det.update(&keys, 1_900), EscapeChordState::LatchedUntilRelease);

    // Extra key (e.g. Ctrl+Alt+Shift+S) resets detector and never triggers escape.
    keys.set(hid::S.0, true);
    assert_eq!(det.update(&keys, 2_000), EscapeChordState::Idle);
    assert_eq!(det.update(&keys, 3_500), EscapeChordState::Idle);
}

#[test]
fn wan_mouse_coalescer_and_arrival_smoother_lossless_delta_sum() {
    // 1. Client-side 250 Hz (4 ms) coalescer lossless accumulation including i16 overflow.
    let mut coalescer = MouseDeltaCoalescer::new(MouseCoalesceRate::Hz250);
    let samples = [(10i16, -5i16), (25, 13), (-7, 4), (100, -50), (30_000, 0), (10_000, 0)];
    let expected_dx: i64 = samples.iter().map(|s| i64::from(s.0)).sum();
    let expected_dy: i64 = samples.iter().map(|s| i64::from(s.1)).sum();

    let mut emitted_dx: i64 = 0;
    let mut emitted_dy: i64 = 0;
    for (idx, &(dx, dy)) in samples.iter().enumerate() {
        if let Some((ex, ey)) = coalescer.push_delta(dx, dy, (idx as u64) * 1_000) {
            emitted_dx += i64::from(ex);
            emitted_dy += i64::from(ey);
        }
    }
    while let Some((ex, ey)) = coalescer.force_flush(100_000) {
        emitted_dx += i64::from(ex);
        emitted_dy += i64::from(ey);
    }
    assert_eq!(emitted_dx, expected_dx);
    assert_eq!(emitted_dy, expected_dy);

    // 2. Host-side ArrivalJitterSmoother: 3 bunched WAN packets spread over 2..4 ms with exact sum.
    let mut smoother = ArrivalJitterSmoother::new();
    let bunched_inputs = [(17i16, -11i16, 10_000u64), (23, -19, 10_200), (13, -7, 10_400)];
    let want_dx: i64 = bunched_inputs.iter().map(|p| i64::from(p.0)).sum();
    let want_dy: i64 = bunched_inputs.iter().map(|p| i64::from(p.1)).sum();

    for &(dx, dy, ts) in &bunched_inputs {
        smoother.ingest(dx, dy, ts);
    }
    assert!(
        (2..=4).contains(&smoother.remaining_steps()),
        "bunched burst must spread over 2..=4 micro-steps"
    );

    let mut got_dx: i64 = 0;
    let mut got_dy: i64 = 0;
    let mut steps_emitted = 0u32;
    for t in (10_400..=16_000).step_by(500) {
        if let Some((sx, sy)) = smoother.tick(t) {
            got_dx += i64::from(sx);
            got_dy += i64::from(sy);
            steps_emitted += 1;
        }
    }
    assert!(steps_emitted >= 2, "must spread across multiple micro-steps");
    assert_eq!(got_dx, want_dx);
    assert_eq!(got_dy, want_dy);
    assert_eq!(smoother.pending(), (0, 0));
}

// ============================================================================
// 3. 4-Slot Gamepad Normalization, Curves, Throttling & Rumble Router Tests
// ============================================================================

#[test]
fn gamepad_normalizer_deadzone_curves_y_flip_switch_swap_seq_and_throttle() {
    // 1. Radial deadzone (8% = 2621) & outer anti-clipping (98%).
    let lin_cfg = StickCurveConfig::default();
    assert_eq!(normalize_stick_pair(2000, 1500, false, &lin_cfg), (0, 0)); // mag = 2500 <= 2621
    assert_ne!(normalize_stick_pair(2000, 2000, false, &lin_cfg), (0, 0)); // mag = 2828 > 2621
    assert_eq!(normalize_stick_pair(32200, 0, false, &lin_cfg), (32767, 0)); // >= 98% saturates

    // 2. Compare all 3 response curves at midpoint deflection.
    let agg_cfg = StickCurveConfig {
        curve: StickResponseCurve::Aggressive,
        ..Default::default()
    };
    let prec_cfg = StickCurveConfig {
        curve: StickResponseCurve::Precision,
        ..Default::default()
    };
    let (lin_x, _) = normalize_stick_pair(17_500, 0, false, &lin_cfg);
    let (agg_x, _) = normalize_stick_pair(17_500, 0, false, &agg_cfg);
    let (prec_x, _) = normalize_stick_pair(17_500, 0, false, &prec_cfg);
    assert!(agg_x > lin_x && lin_x > prec_x && prec_x > 0);

    // 3. Android Y-axis inversion (including i16::MIN safe handling) & Switch A/B-X/Y swap.
    let (_, flipped_up) = normalize_stick_pair(0, i16::MIN, true, &lin_cfg);
    assert_eq!(flipped_up, 32767);

    let orig_btns = (GamepadButtons::A | GamepadButtons::X | GamepadButtons::DPAD_UP).bits();
    let swapped = remap_switch_ab_xy(orig_btns);
    assert_eq!(
        swapped,
        (GamepadButtons::B | GamepadButtons::Y | GamepadButtons::DPAD_UP).bits()
    );

    // 4. Full normalizer: slot bounds, out-of-order report_seq drop, 120Hz active vs 10Hz idle throttle.
    let mut norm = GamepadNormalizer::new();
    norm.set_slot_config(
        0,
        GamepadSlotConfig {
            invert_y_axis: true,
            swap_ab_xy: true,
            active_rate: GamepadReportRate::Hz120,
            ..Default::default()
        },
    )
    .unwrap();

    let bad_slot = GamepadState {
        slot_index: 4,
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
        flags: GamepadFlags::CONNECTED.bits(),
    };
    assert_eq!(
        norm.process_report(&bad_slot, 0),
        Err(GamepadError::InvalidSlot { slot: 4 })
    );

    let make_gp = |seq: u32, buttons: u32, ly: i16| GamepadState {
        slot_index: 0,
        profile_hint: GamepadProfileHint::SwitchPro as u8,
        buttons,
        left_trigger: 0,
        right_trigger: 0,
        left_stick_x: 0,
        left_stick_y: ly,
        right_stick_x: 0,
        right_stick_y: 0,
        report_seq: seq,
        battery_level: 85,
        flags: GamepadFlags::CONNECTED.bits(),
    };

    // First report emits immediately with Y inverted and A->B swapped.
    let r1 = norm
        .process_report(&make_gp(10, GamepadButtons::A.bits(), -20_000), 1_000)
        .unwrap();
    let emitted = match r1 {
        GamepadProcessResult::Emit(s) => s,
        other => panic!("expected Emit, got {other:?}"),
    };
    let eb = emitted.buttons;
    let ely = emitted.left_stick_y;
    assert_eq!(eb, GamepadButtons::B.bits());
    assert!(ely > 0, "negative raw Y must invert to positive up");

    // Wire roundtrip check (exact 24 bytes).
    let mut gp_wire = [0u8; GAMEPAD_STATE_WIRE_BYTES];
    assert_eq!(encode_gamepad_state(&emitted, &mut gp_wire).unwrap(), 24);
    assert_eq!(decode_gamepad_state(&gp_wire).unwrap(), emitted);

    // Out-of-order / duplicate report_seq is dropped.
    assert_eq!(
        norm.process_report(&make_gp(9, GamepadButtons::A.bits(), -20_000), 20_000)
            .unwrap(),
        GamepadProcessResult::DroppedOutOfOrder {
            seq: 9,
            last_seq: 10
        }
    );

    // Changed state within 120Hz interval (4ms < 8.333ms) is throttled.
    assert_eq!(
        norm.process_report(&make_gp(11, GamepadButtons::X.bits(), -20_000), 5_000)
            .unwrap(),
        GamepadProcessResult::Throttled
    );
    // Changed state after 120Hz interval (10ms >= 8.333ms) emits.
    assert!(matches!(
        norm.process_report(&make_gp(12, GamepadButtons::X.bits(), -20_000), 11_000)
            .unwrap(),
        GamepadProcessResult::Emit(_)
    ));
    // Identical idle state at +50ms (< 100ms 10Hz keepalive) is throttled; at +100ms emits keepalive.
    assert_eq!(
        norm.process_report(&make_gp(13, GamepadButtons::X.bits(), -20_000), 61_000)
            .unwrap(),
        GamepadProcessResult::Throttled
    );
    assert!(matches!(
        norm.process_report(&make_gp(14, GamepadButtons::X.bits(), -20_000), 111_000)
            .unwrap(),
        GamepadProcessResult::Emit(_)
    ));
}

#[test]
fn gamepad_rumble_router_wire_clamp_stop_bypass_and_disconnect_zero() {
    let mut router = GamepadRumbleRouter::new();

    // ViGEm u8 -> u16 + Android weighted amplitude helper.
    let ev = GamepadRumbleRouter::from_vigem_u8(1, 200, 100).unwrap();
    assert_eq!(ev.large_motor, 200 * 257);
    assert_eq!(ev.small_motor, 100 * 257);
    assert_eq!(GamepadRumbleRouter::to_android_linear_amplitude(ev), 170);

    // 6-byte wire encode/decode roundtrip.
    let mut buf = [0u8; GAMEPAD_RUMBLE_WIRE_BYTES];
    assert_eq!(GamepadRumbleRouter::encode_wire(ev, &mut buf).unwrap(), 6);
    assert_eq!(buf[0], 0x05);
    assert_eq!(GamepadRumbleRouter::decode_wire(&buf).unwrap(), ev);

    // Clamping & 16 ms throttle for non-zero updates.
    let d1 = router
        .submit_clamped(1, 60_000, 50_000, 40_000, 1_000)
        .unwrap()
        .expect("first rumble emits");
    assert_eq!(d1.event.large_motor, 40_000);
    assert_eq!(d1.event.small_motor, 40_000);
    assert_eq!(d1.send_count, 1);

    // Within 16 ms -> non-zero update throttled.
    assert!(router
        .submit_clamped(1, 30_000, 10_000, 65_535, 5_000)
        .unwrap()
        .is_none());

    // Stop signal (0, 0) immediately bypasses 16 ms throttle and requests double send!
    let stop = router
        .submit(
            GamepadRumbleEvent {
                slot_index: 1,
                large_motor: 0,
                small_motor: 0,
            },
            6_000,
        )
        .unwrap()
        .expect("stop bypasses throttle");
    assert_eq!(stop.send_count, 2);
    assert_eq!(stop.event.large_motor, 0);
    assert_eq!(stop.event.small_motor, 0);

    // Disconnect zeroing clears active slot and emits double-send stop.
    router
        .submit(
            GamepadRumbleEvent {
                slot_index: 2,
                large_motor: 50_000,
                small_motor: 20_000,
            },
            30_000,
        )
        .unwrap();
    let zero_disc = router
        .on_slot_disconnected(2)
        .unwrap()
        .expect("active slot emits zeroing stop");
    assert_eq!(zero_disc.send_count, 2);
    assert_eq!(router.current_motors(2).unwrap(), (0, 0));
}

// ============================================================================
// 4. Android Dual-Mode Touch Arbitrator & Programmable Virtual HUD Tests
// ============================================================================

#[test]
fn touch_arbitrator_direct_and_trackpad_modes_plus_hud_priority() {
    let surface = TouchSurfaceSpec::new(2400.0, 1080.0, 3.0);

    // --- Mode B: DirectTouch (tap -> abs click, long press -> right click, 2-finger pinch & scroll) ---
    let mut direct = TouchArbitrator::new(
        TouchInteractionMode::DirectTouch,
        surface,
        TouchArbitratorConfig::default(),
    );
    let mut out = Vec::new();
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 1,
            phase: TouchPhase::Down,
            x_px: 1200.0,
            y_px: 540.0,
            timestamp_ms: 100,
        },
        &mut out,
    );
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 1,
            phase: TouchPhase::Up,
            x_px: 1205.0,
            y_px: 542.0,
            timestamp_ms: 180,
        },
        &mut out,
    );
    assert!(out.iter().any(|a| matches!(a, TouchAction::Input(InputEvent::MouseMoveAbs { .. }))));
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_LEFT,
        pressed: true
    })));
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_LEFT,
        pressed: false
    })));

    // Long press >= 400 ms -> right click.
    out.clear();
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 2,
            phase: TouchPhase::Down,
            x_px: 600.0,
            y_px: 540.0,
            timestamp_ms: 500,
        },
        &mut out,
    );
    direct.tick(900, &mut out);
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_RIGHT,
        pressed: true
    })));
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 2,
            phase: TouchPhase::Up,
            x_px: 600.0,
            y_px: 540.0,
            timestamp_ms: 950,
        },
        &mut out,
    );
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_RIGHT,
        pressed: false
    })));

    // 2-finger pinch zoom -> ViewportZoom (local only).
    out.clear();
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 10,
            phase: TouchPhase::Down,
            x_px: 1000.0,
            y_px: 540.0,
            timestamp_ms: 1_000,
        },
        &mut out,
    );
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 11,
            phase: TouchPhase::Down,
            x_px: 1200.0,
            y_px: 540.0,
            timestamp_ms: 1_005,
        },
        &mut out,
    );
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 11,
            phase: TouchPhase::Move,
            x_px: 1400.0, // +200px (~66dp > 24dp pinch threshold)
            y_px: 540.0,
            timestamp_ms: 1_030,
        },
        &mut out,
    );
    assert!(out
        .iter()
        .any(|a| matches!(a, TouchAction::ViewportZoom { scale_factor, .. } if *scale_factor > 1.5)));
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 10,
            phase: TouchPhase::Up,
            x_px: 1000.0,
            y_px: 540.0,
            timestamp_ms: 1_050,
        },
        &mut out,
    );
    direct.process_touch(
        TouchPointerEvent {
            pointer_id: 11,
            phase: TouchPhase::Up,
            x_px: 1400.0,
            y_px: 540.0,
            timestamp_ms: 1_050,
        },
        &mut out,
    );

    // --- Mode A: TrackpadPointer (relative accel, 1-finger tap, 2-finger tap, 2-finger drag, edge scroll) ---
    let mut trackpad = TouchArbitrator::new(
        TouchInteractionMode::TrackpadPointer,
        surface,
        TouchArbitratorConfig {
            trackpad_two_finger_mode: TrackpadTwoFingerMode::Drag,
            ..Default::default()
        },
    );

    // 1-finger tap -> left click after 220ms window.
    out.clear();
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 1,
            phase: TouchPhase::Down,
            x_px: 1000.0,
            y_px: 500.0,
            timestamp_ms: 10,
        },
        &mut out,
    );
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 1,
            phase: TouchPhase::Up,
            x_px: 1002.0,
            y_px: 501.0,
            timestamp_ms: 80,
        },
        &mut out,
    );
    assert!(out.is_empty(), "waits 220ms double-tap window");
    trackpad.tick(305, &mut out);
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_LEFT,
        pressed: true
    })));

    // 2-finger tap -> right click.
    out.clear();
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 2,
            phase: TouchPhase::Down,
            x_px: 1000.0,
            y_px: 500.0,
            timestamp_ms: 400,
        },
        &mut out,
    );
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 3,
            phase: TouchPhase::Down,
            x_px: 1120.0,
            y_px: 500.0,
            timestamp_ms: 405,
        },
        &mut out,
    );
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 2,
            phase: TouchPhase::Up,
            x_px: 1002.0,
            y_px: 502.0,
            timestamp_ms: 480,
        },
        &mut out,
    );
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 3,
            phase: TouchPhase::Up,
            x_px: 1122.0,
            y_px: 501.0,
            timestamp_ms: 485,
        },
        &mut out,
    );
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_RIGHT,
        pressed: true
    })));

    // Right-edge scroll strip -> MouseWheel (no pointer movement).
    out.clear();
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 4,
            phase: TouchPhase::Down,
            x_px: 2350.0, // > 94% right edge
            y_px: 400.0,
            timestamp_ms: 600,
        },
        &mut out,
    );
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 4,
            phase: TouchPhase::Move,
            x_px: 2350.0,
            y_px: 520.0,
            timestamp_ms: 630,
        },
        &mut out,
    );
    assert!(out
        .iter()
        .any(|a| matches!(a, TouchAction::Input(InputEvent::MouseWheel { delta_y, .. }) if *delta_y != 0)));
    assert!(!out
        .iter()
        .any(|a| matches!(a, TouchAction::Input(InputEvent::MouseMoveRel { .. }))));
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 4,
            phase: TouchPhase::Up,
            x_px: 2350.0,
            y_px: 520.0,
            timestamp_ms: 650,
        },
        &mut out,
    );

    // 2-finger drag in TrackpadTwoFingerMode::Drag -> holds Left button + relative move.
    out.clear();
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 5,
            phase: TouchPhase::Down,
            x_px: 800.0,
            y_px: 500.0,
            timestamp_ms: 700,
        },
        &mut out,
    );
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 6,
            phase: TouchPhase::Down,
            x_px: 920.0,
            y_px: 500.0,
            timestamp_ms: 705,
        },
        &mut out,
    );
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 5,
            phase: TouchPhase::Move,
            x_px: 900.0,
            y_px: 500.0,
            timestamp_ms: 725,
        },
        &mut out,
    );
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_LEFT,
        pressed: true
    })));
    assert!(out
        .iter()
        .any(|a| matches!(a, TouchAction::Input(InputEvent::MouseMoveRel { dx, .. }) if *dx > 0)));
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 5,
            phase: TouchPhase::Up,
            x_px: 900.0,
            y_px: 500.0,
            timestamp_ms: 750,
        },
        &mut out,
    );
    trackpad.process_touch(
        TouchPointerEvent {
            pointer_id: 6,
            phase: TouchPhase::Up,
            x_px: 920.0,
            y_px: 500.0,
            timestamp_ms: 750,
        },
        &mut out,
    );
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_LEFT,
        pressed: false
    })));

    // HUD Hit-test priority: touching FPS Reload button bypasses desktop pointer completely.
    let mut hud = HudRuntimeEngine::new(HudLayoutProfile::preset_fps_shooter(), surface).unwrap();
    out.clear();
    let reload_x = 0.78 * 2400.0;
    let reload_y = 0.78 * 1080.0;
    trackpad.process_touch_with_hud(
        TouchPointerEvent {
            pointer_id: 99,
            phase: TouchPhase::Down,
            x_px: reload_x,
            y_px: reload_y,
            timestamp_ms: 1_000,
        },
        Some(&mut hud),
        &mut out,
    );
    assert!(trackpad.is_hud_captured(99));
    assert!(out.contains(&TouchAction::Input(InputEvent::Key {
        hid: hid::R,
        pressed: true,
        modifiers: 0
    })));
    assert!(!out
        .iter()
        .any(|a| matches!(a, TouchAction::Input(InputEvent::MouseMoveRel { .. }))));
}

#[test]
fn hud_runtime_engine_stick_lookpad_macro_turbo_toggle_and_skill_wheel() {
    let surface = TouchSurfaceSpec::new(2000.0, 1000.0, 2.0);

    // All 3 built-in presets must validate cleanly.
    let fps = HudLayoutProfile::preset_fps_shooter();
    let moba = HudLayoutProfile::preset_moba();
    let arpg = HudLayoutProfile::preset_action_rpg();
    assert!(fps.validate().is_ok());
    assert!(moba.validate().is_ok());
    assert!(arpg.validate().is_ok());

    let mut engine = HudRuntimeEngine::new(fps, surface).unwrap();
    let mut out = Vec::new();

    // 1. VirtualStick (WASD 8-way + outer-ring sprint LeftShift).
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 1,
            phase: TouchPhase::Down,
            x_px: 0.16 * 2000.0,
            y_px: 0.72 * 1000.0,
            timestamp_ms: 0,
        },
        &mut out,
    );
    // Push full up-right (45 deg, magnitude >= 1.0 -> triggers W + D + LeftShift).
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 1,
            phase: TouchPhase::Move,
            x_px: (0.16 + 0.10) * 2000.0,
            y_px: (0.72 - 0.10) * 1000.0,
            timestamp_ms: 16,
        },
        &mut out,
    );
    assert!(out.contains(&TouchAction::Input(InputEvent::Key {
        hid: hid::W,
        pressed: true,
        modifiers: 0
    })));
    assert!(out.contains(&TouchAction::Input(InputEvent::Key {
        hid: hid::D,
        pressed: true,
        modifiers: 0
    })));
    assert!(out.contains(&TouchAction::Input(InputEvent::Key {
        hid: hid::LEFT_SHIFT,
        pressed: true,
        modifiers: 0
    })));
    out.clear();
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 1,
            phase: TouchPhase::Up,
            x_px: (0.16 + 0.10) * 2000.0,
            y_px: (0.72 - 0.10) * 1000.0,
            timestamp_ms: 32,
        },
        &mut out,
    );
    assert!(out.contains(&TouchAction::Input(InputEvent::Key {
        hid: hid::W,
        pressed: false,
        modifiers: 0
    })));
    assert!(out.contains(&TouchAction::Input(InputEvent::Key {
        hid: hid::LEFT_SHIFT,
        pressed: false,
        modifiers: 0
    })));

    // 2. Right LookPad (FPS relative mouse delta) while NOT hitting higher-priority buttons.
    out.clear();
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 2,
            phase: TouchPhase::Down,
            x_px: 0.55 * 2000.0,
            y_px: 0.20 * 1000.0,
            timestamp_ms: 50,
        },
        &mut out,
    );
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 2,
            phase: TouchPhase::Move,
            x_px: 0.55 * 2000.0 + 20.0,
            y_px: 0.20 * 1000.0 - 10.0,
            timestamp_ms: 66,
        },
        &mut out,
    );
    assert!(out
        .iter()
        .any(|a| matches!(a, TouchAction::Input(InputEvent::MouseMoveRel { dx, dy }) if *dx > 0 && *dy < 0)));
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 2,
            phase: TouchPhase::Up,
            x_px: 0.55 * 2000.0 + 20.0,
            y_px: 0.20 * 1000.0 - 10.0,
            timestamp_ms: 80,
        },
        &mut out,
    );

    // 3. MacroChord button (Shift + E) presses in order and releases in reverse.
    out.clear();
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 3,
            phase: TouchPhase::Down,
            x_px: 0.76 * 2000.0,
            y_px: 0.36 * 1000.0,
            timestamp_ms: 100,
        },
        &mut out,
    );
    assert_eq!(
        out,
        vec![
            TouchAction::Input(InputEvent::Key {
                hid: hid::LEFT_SHIFT,
                pressed: true,
                modifiers: 0
            }),
            TouchAction::Input(InputEvent::Key {
                hid: hid::E,
                pressed: true,
                modifiers: 0
            }),
        ]
    );
    out.clear();
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 3,
            phase: TouchPhase::Up,
            x_px: 0.76 * 2000.0,
            y_px: 0.36 * 1000.0,
            timestamp_ms: 140,
        },
        &mut out,
    );
    assert_eq!(
        out,
        vec![
            TouchAction::Input(InputEvent::Key {
                hid: hid::E,
                pressed: false,
                modifiers: 0
            }),
            TouchAction::Input(InputEvent::Key {
                hid: hid::LEFT_SHIFT,
                pressed: false,
                modifiers: 0
            }),
        ]
    );

    // 4. Toggle ADS button with GyroAimActive.
    out.clear();
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 4,
            phase: TouchPhase::Down,
            x_px: 0.91 * 2000.0,
            y_px: 0.42 * 1000.0,
            timestamp_ms: 200,
        },
        &mut out,
    );
    assert!(engine.is_gyro_aim_active());
    assert!(out.contains(&TouchAction::GyroAimActive(true)));
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_RIGHT,
        pressed: true
    })));

    // 5. Turbo button rapid-fire ticks.
    out.clear();
    engine.process_touch(
        TouchPointerEvent {
            pointer_id: 5,
            phase: TouchPhase::Down,
            x_px: 0.72 * 2000.0,
            y_px: 0.55 * 1000.0,
            timestamp_ms: 300,
        },
        &mut out,
    );
    engine.tick(350, &mut out);
    engine.tick(400, &mut out);
    let f_events = out
        .iter()
        .filter(|a| matches!(a, TouchAction::Input(InputEvent::Key { hid, .. }) if *hid == hid::F))
        .count();
    assert!(f_events >= 3, "turbo must emit alternating press/release pulses");

    // 6. SkillWheel (MOBA Q): press-drag-release casts directional skill, drag beyond cancel_radius cancels.
    let mut moba_engine = HudRuntimeEngine::new(moba, surface).unwrap();
    out.clear();
    moba_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 10,
            phase: TouchPhase::Down,
            x_px: 0.72 * 2000.0,
            y_px: 0.80 * 1000.0,
            timestamp_ms: 0,
        },
        &mut out,
    );
    moba_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 10,
            phase: TouchPhase::Move,
            x_px: 0.77 * 2000.0, // drag right within cancel_radius (0.18)
            y_px: 0.80 * 1000.0,
            timestamp_ms: 20,
        },
        &mut out,
    );
    moba_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 10,
            phase: TouchPhase::Up,
            x_px: 0.77 * 2000.0,
            y_px: 0.80 * 1000.0,
            timestamp_ms: 40,
        },
        &mut out,
    );
    assert!(out.contains(&TouchAction::Input(InputEvent::Key {
        hid: hid::Q,
        pressed: true,
        modifiers: 0
    })));
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_LEFT,
        pressed: true
    })));
    assert!(out.contains(&TouchAction::Input(InputEvent::Key {
        hid: hid::Q,
        pressed: false,
        modifiers: 0
    })));

    // Cancel drag beyond cancel_radius (0.18): emits right-click cancel, NO left-click confirm!
    out.clear();
    moba_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 11,
            phase: TouchPhase::Down,
            x_px: 0.72 * 2000.0,
            y_px: 0.80 * 1000.0,
            timestamp_ms: 100,
        },
        &mut out,
    );
    moba_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 11,
            phase: TouchPhase::Move,
            x_px: 0.50 * 2000.0, // distance 0.22 > cancel_radius 0.18
            y_px: 0.80 * 1000.0,
            timestamp_ms: 120,
        },
        &mut out,
    );
    moba_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 11,
            phase: TouchPhase::Up,
            x_px: 0.50 * 2000.0,
            y_px: 0.80 * 1000.0,
            timestamp_ms: 140,
        },
        &mut out,
    );
    assert!(!out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_LEFT,
        pressed: true
    })));
    assert!(out.contains(&TouchAction::Input(InputEvent::MouseButton {
        button: MOUSE_BTN_RIGHT,
        pressed: true
    })));

    // 7. Timed MacroSequence execution test.
    let seq_profile = HudLayoutProfile {
        profile_id: "macro_seq_test".to_string(),
        name: "Macro Sequence".to_string(),
        version: 1,
        global_opacity: 0.8,
        controls: vec![HudControl {
            id: "btn_seq".to_string(),
            priority: 10,
            kind: HudControlKind::ActionButton {
                center_norm: [0.5, 0.5],
                radius_norm: 0.1,
                label: "Seq".to_string(),
                trigger: ButtonTrigger::Key(hid::NUM_1.0),
                behavior: ButtonBehavior::MacroSequence {
                    steps: vec![
                        MacroStep::KeyDown(hid::NUM_3.0),
                        MacroStep::DelayMs(25),
                        MacroStep::KeyUp(hid::NUM_3.0),
                    ],
                },
                enables_gyro_aim: false,
            },
        }],
    };
    let mut seq_engine = HudRuntimeEngine::new(seq_profile, surface).unwrap();
    out.clear();
    seq_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 20,
            phase: TouchPhase::Down,
            x_px: 1000.0,
            y_px: 500.0,
            timestamp_ms: 100,
        },
        &mut out,
    );
    assert_eq!(
        out,
        vec![TouchAction::Input(InputEvent::Key {
            hid: HidKeyCode(hid::NUM_3.0),
            pressed: true,
            modifiers: 0
        })]
    );
    out.clear();
    seq_engine.tick(124, &mut out);
    assert!(out.is_empty());
    seq_engine.tick(125, &mut out);
    assert_eq!(
        out,
        vec![TouchAction::Input(InputEvent::Key {
            hid: HidKeyCode(hid::NUM_3.0),
            pressed: false,
            modifiers: 0
        })]
    );

    // 8. Action RPG preset: AnalogGamepad VirtualStick, GamepadRightStick LookPad, and release_all().
    let mut arpg_engine = HudRuntimeEngine::new(arpg, surface).unwrap();
    out.clear();
    arpg_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 30,
            phase: TouchPhase::Down,
            x_px: 0.16 * 2000.0,
            y_px: 0.72 * 1000.0,
            timestamp_ms: 0,
        },
        &mut out,
    );
    arpg_engine.process_touch(
        TouchPointerEvent {
            pointer_id: 30,
            phase: TouchPhase::Move,
            x_px: 0.24 * 2000.0, // right
            y_px: 0.64 * 1000.0, // up
            timestamp_ms: 16,
        },
        &mut out,
    );
    assert!(out.iter().any(|a| matches!(
        a,
        TouchAction::Input(InputEvent::Gamepad(gp)) if gp.left_stick_x > 10_000 && gp.left_stick_y > 10_000
    )));
    out.clear();
    arpg_engine.release_all(&mut out);
    assert!(out.iter().any(|a| matches!(
        a,
        TouchAction::Input(InputEvent::Gamepad(gp)) if gp.left_stick_x == 0 && gp.left_stick_y == 0
    )));
}

#[test]
fn regression_gate_b_overflow_clamp_nan_and_default_rumble_throttle() {
    // 1. ArrivalJitterSmoother::with_config with min > 4 or min > max must clamp cleanly and never panic.
    let mut s1 = ArrivalJitterSmoother::with_config(1_000, 1_500, 5, 6);
    s1.ingest(20, -12, 1_000);
    s1.ingest(20, -12, 1_200);
    assert_eq!(s1.remaining_steps(), 4);
    let mut sum_x = 0i64;
    let mut sum_y = 0i64;
    for t in (1_200..=10_000).step_by(500) {
        if let Some((dx, dy)) = s1.tick(t) {
            sum_x += i64::from(dx);
            sum_y += i64::from(dy);
        }
    }
    assert_eq!((sum_x, sum_y), (40, -24));

    let mut s2 = ArrivalJitterSmoother::with_config(1_000, 1_500, 9, 2);
    s2.ingest(8, 4, 100);
    s2.ingest(8, 4, 200);
    assert_eq!(s2.remaining_steps(), 4);

    // 2. RelativeMouseHeuristic::evaluate with extreme i32::MIN / i32::MAX coordinates must not overflow.
    let mut heur = RelativeMouseHeuristic::new();
    let r = heur.evaluate(RelativeHeuristicSample {
        now_ms: 100,
        cursor_visible: false,
        clip_rect_size: None,
        clip_locked_to_window: false,
        cursor_pos: (i32::MAX, i32::MIN),
        window_center: (i32::MIN, i32::MAX),
        had_remote_mouse_input: true,
    });
    assert_eq!(r.mode, MousePointerMode::Absolute);

    // 3. GamepadRumbleRouter::default() must enforce the 16 ms throttle (not 0 us).
    let mut default_router = GamepadRumbleRouter::default();
    assert!(default_router
        .submit(
            GamepadRumbleEvent {
                slot_index: 0,
                large_motor: 30_000,
                small_motor: 10_000,
            },
            1_000,
        )
        .unwrap()
        .is_some());
    assert!(
        default_router
            .submit(
                GamepadRumbleEvent {
                    slot_index: 0,
                    large_motor: 45_000,
                    small_motor: 15_000,
                },
                6_000, // +5 ms < 16 ms -> must be throttled
            )
            .unwrap()
            .is_none(),
        "Default GamepadRumbleRouter must retain 16 ms throttle"
    );
    assert!(default_router
        .submit(
            GamepadRumbleEvent {
                slot_index: 0,
                large_motor: 45_000,
                small_motor: 15_000,
            },
            17_000, // +16 ms -> allowed
        )
        .unwrap()
        .is_some());

    // 4. normalize_stick_pair with NaN / infinite deadzone & outer threshold must never panic.
    let nan_cfg = StickCurveConfig {
        deadzone_norm: f32::NAN,
        outer_anti_clip_norm: f32::NAN,
        curve: StickResponseCurve::Linear,
    };
    assert_eq!(normalize_stick_pair(2000, 1500, false, &nan_cfg), (0, 0));
    assert_eq!(normalize_stick_pair(32767, 0, false, &nan_cfg), (32767, 0));

    let inf_cfg = StickCurveConfig {
        deadzone_norm: f32::INFINITY,
        outer_anti_clip_norm: f32::NEG_INFINITY,
        curve: StickResponseCurve::Precision,
    };
    assert_eq!(normalize_stick_pair(0, 32767, false, &inf_cfg), (0, 32767));
}

#[cfg(feature = "hud-json")]
#[test]
fn hud_json_roundtrip_and_strict_bounds_validation() {
    for preset in [
        HudLayoutProfile::preset_fps_shooter(),
        HudLayoutProfile::preset_moba(),
        HudLayoutProfile::preset_action_rpg(),
    ] {
        let json = preset.to_json().expect("preset must serialize to JSON");
        let parsed = HudLayoutProfile::from_json(&json).expect("preset JSON must re-import");
        assert_eq!(parsed, preset);
    }

    // Reject out-of-bounds coordinates / invalid turbo_hz / invalid slot_index on JSON import.
    let mut bad = HudLayoutProfile::preset_fps_shooter();
    bad.global_opacity = 1.5;
    assert!(bad.to_json().is_err());

    let malicious_json = r#"{
        "profile_id": "bad",
        "name": "Bad Bounds",
        "version": 1,
        "global_opacity": 0.5,
        "controls": [{
            "id": "c1",
            "priority": 10,
            "kind": {
                "ActionButton": {
                    "center_norm": [2.5, 0.5],
                    "radius_norm": 0.05,
                    "label": "OOB",
                    "trigger": { "Key": 4 },
                    "behavior": "Tap",
                    "enables_gyro_aim": false
                }
            }
        }]
    }"#;
    assert!(HudLayoutProfile::from_json(malicious_json).is_err());
}
