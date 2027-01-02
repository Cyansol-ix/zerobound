use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use zb_capture::{
    CaptureBackendKind, DPB_KEEPALIVE_INTERVAL_MS, DirtyRectTracker, FrameEncodeAction,
    IDLE_0FPS_MIN_FRAMES, IDLE_0FPS_THRESHOLD_MS, IDLE_HEARTBEAT_INTERVAL_MS,
    MAX_TRACKED_DIRTY_RECTS, MediaError, NativeFrameHandle, OwnedSurfaceLease,
    PlatformScreenCapturer, ScreenCapturer, SurfaceLease, ZeroFpsController, ZeroFpsState, ffi,
    mac_status_to_result, win_status_to_result,
};
use zb_proto::DirtyRect;

#[test]
fn dirty_rect_clipping_and_static_detection() {
    let mut tracker = DirtyRectTracker::new(1920, 1080);

    // Empty input -> clean static frame.
    let summary = tracker.ingest(&[]);
    assert!(summary.is_static);
    assert_eq!(summary.rect_count, 0);
    assert_eq!(summary.total_area, 0);
    assert_eq!(summary.coverage_ratio, 0.0);

    // Out-of-bounds and degenerate rects are discarded -> still static.
    let summary = tracker.ingest(&[
        DirtyRect {
            x: -50,
            y: -50,
            width: 50,
            height: 50,
        },
        DirtyRect {
            x: 1920,
            y: 0,
            width: 100,
            height: 100,
        },
        DirtyRect {
            x: 100,
            y: 100,
            width: 0,
            height: 40,
        },
        DirtyRect {
            x: 100,
            y: 100,
            width: 40,
            height: -5,
        },
    ]);
    assert!(summary.is_static);
    assert!(tracker.is_static());

    // Partially overlapping frame edges get clipped cleanly to [0, 1920] x [0, 1080].
    let summary = tracker.ingest(&[
        DirtyRect {
            x: -20,
            y: -10,
            width: 120,
            height: 60,
        },
        DirtyRect {
            x: 1850,
            y: 1000,
            width: 200,
            height: 200,
        },
    ]);
    assert!(!summary.is_static);
    assert_eq!(summary.rect_count, 2);
    // Clipped rect 1: (0, 0, 100, 50) -> area 5_000
    // Clipped rect 2: (1850, 1000, 70, 80) -> area 5_600
    assert_eq!(summary.total_area, 10_600);
    assert!(!tracker.rects().spilled());
}

#[test]
fn dirty_rect_merging_and_8_slot_inline_cap() {
    let mut tracker = DirtyRectTracker::new(1920, 1080);

    // Overlapping + edge-touching rects merge via fixpoint into a single bounding rect.
    let summary = tracker.ingest(&[
        DirtyRect {
            x: 10,
            y: 10,
            width: 100,
            height: 100,
        },
        DirtyRect {
            x: 110,
            y: 10,
            width: 100,
            height: 100,
        },
        DirtyRect {
            x: 50,
            y: 80,
            width: 120,
            height: 60,
        },
    ]);
    assert_eq!(summary.rect_count, 1);
    assert_eq!(
        tracker.rects()[0],
        DirtyRect {
            x: 10,
            y: 10,
            width: 200,
            height: 130,
        }
    );
    assert_eq!(summary.total_area, 200 * 130);

    // Push 20 disjoint rectangles -> strictly bounded to <= 8 inline entries with ZERO heap spill.
    tracker.clear();
    for i in 0..20 {
        let col = i % 5;
        let row = i / 5;
        assert!(tracker.push_rect(DirtyRect {
            x: col * 300 + 10,
            y: row * 220 + 10,
            width: 40,
            height: 40,
        }));
    }
    assert!(tracker.rects().len() <= MAX_TRACKED_DIRTY_RECTS);
    assert!(!tracker.rects().spilled());
    assert!(tracker.total_dirty_area() >= 20 * 40 * 40);

    // Take inline rects without spilling.
    let taken = tracker.take_rects();
    assert!(taken.len() <= MAX_TRACKED_DIRTY_RECTS);
    assert!(!taken.spilled());
    assert!(tracker.is_static());
}

#[test]
fn zero_fps_requires_both_180ms_and_3_frames_then_wakes_instantly() {
    let mut ctrl = ZeroFpsController::new(0);
    assert_eq!(ctrl.state(), ZeroFpsState::ActiveStreaming);

    // Active frame resets timers at t = 10 ms.
    let d0 = ctrl.on_frame_observed(10_000, true, false);
    assert_eq!(d0.state, ZeroFpsState::ActiveStreaming);
    assert_eq!(d0.action, FrameEncodeAction::EncodeFrame);
    assert!(d0.keep_encoder_alive);

    // High-refresh case (144Hz): 3 consecutive static frames arrive within 21 ms (< 180 ms).
    // Must stay in CooldownCheck and NOT enter Idle0Fps prematurely.
    for step in 1..=IDLE_0FPS_MIN_FRAMES {
        let now_us = 10_000 + u64::from(step) * 7_000;
        let dec = ctrl.on_frame_observed(now_us, false, false);
        assert_eq!(dec.state, ZeroFpsState::CooldownCheck);
        assert_eq!(dec.action, FrameEncodeAction::EncodeFrame);
        assert!(dec.keep_encoder_alive);
    }

    // Still under 180 ms threshold at +179 ms -> remains CooldownCheck.
    let dec_179 = ctrl.on_frame_observed(10_000 + (IDLE_0FPS_THRESHOLD_MS - 1) * 1000, false, false);
    assert_eq!(dec_179.state, ZeroFpsState::CooldownCheck);

    // At +180 ms with >= 3 consecutive static frames -> transitions to Idle0Fps.
    let idle_enter_us = 10_000 + IDLE_0FPS_THRESHOLD_MS * 1000;
    let dec_180 = ctrl.on_frame_observed(idle_enter_us, false, false);
    assert_eq!(dec_180.state, ZeroFpsState::Idle0Fps);
    assert_eq!(dec_180.action, FrameEncodeAction::SkipEncode);
    assert!(dec_180.keep_encoder_alive);
    assert!(ctrl.is_idle());
    assert_eq!(ctrl.recommended_acquire_timeout(60), Duration::from_millis(100));

    // Verify 200 ms telemetry heartbeat trigger during Idle0Fps.
    let hb_us = idle_enter_us + IDLE_HEARTBEAT_INTERVAL_MS * 1000;
    let dec_hb = ctrl.on_capture_timeout(hb_us);
    assert_eq!(dec_hb.state, ZeroFpsState::Idle0Fps);
    assert_eq!(dec_hb.action, FrameEncodeAction::SkipEncode);
    assert!(dec_hb.send_idle_heartbeat);
    assert!(dec_hb.keep_encoder_alive);

    // Verify 5000 ms DPB keepalive Skip/P-frame trigger while remaining Idle0Fps.
    let keepalive_us = idle_enter_us + DPB_KEEPALIVE_INTERVAL_MS * 1000;
    let dec_dpb = ctrl.on_capture_timeout(keepalive_us);
    assert_eq!(dec_dpb.state, ZeroFpsState::Idle0Fps);
    assert_eq!(dec_dpb.action, FrameEncodeAction::EmitDpbKeepaliveFrame);
    assert!(dec_dpb.send_idle_heartbeat);
    assert!(dec_dpb.keep_encoder_alive);
    assert_eq!(ctrl.stats().total_dpb_keepalives, 1);

    // Instant wakeup (< 0.5 ms later, e.g. +200 us) on a single dirty rect!
    let wake_us = keepalive_us + 200;
    let dec_wake = ctrl.on_frame_observed(wake_us, true, false);
    assert_eq!(dec_wake.state, ZeroFpsState::ActiveStreaming);
    assert_eq!(dec_wake.action, FrameEncodeAction::EncodeFrame);
    assert!(dec_wake.woke_from_idle);
    assert!(dec_wake.keep_encoder_alive);
    assert_eq!(ctrl.stats().total_wakeups, 1);
    assert_eq!(ctrl.consecutive_static_frames(), 0);
}

#[test]
fn zero_fps_requires_min_3_frames_even_when_180ms_elapsed_and_wakes_on_input() {
    let mut ctrl = ZeroFpsController::new(0);

    // Frame 1 static at 200 ms (>= 180 ms, but only 1 static frame < 3).
    let d1 = ctrl.on_capture_timeout(200_000);
    assert_eq!(d1.state, ZeroFpsState::CooldownCheck);
    assert_eq!(d1.action, FrameEncodeAction::SkipEncode);

    // Frame 2 static at 220 ms (2 < 3).
    let d2 = ctrl.on_capture_timeout(220_000);
    assert_eq!(d2.state, ZeroFpsState::CooldownCheck);

    // Frame 3 static at 240 ms (3 >= 3 AND >= 180 ms) -> enters Idle0Fps.
    let d3 = ctrl.on_capture_timeout(240_000);
    assert_eq!(d3.state, ZeroFpsState::Idle0Fps);
    assert!(d3.keep_encoder_alive);

    // Remote input event wakes immediately back to ActiveStreaming without destroying encoder.
    let d_in = ctrl.on_input_activity(240_150);
    assert_eq!(d_in.state, ZeroFpsState::ActiveStreaming);
    assert!(d_in.woke_from_idle);
    assert!(d_in.keep_encoder_alive);
}

#[test]
fn owned_surface_lease_drops_native_resource_exactly_once() {
    let release_count = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&release_count);

    let dummy_handle = NativeFrameHandle::CpuFallback {
        data: core::ptr::null(),
        stride: 0,
        byte_len: 0,
    };

    let lease = Arc::new(OwnedSurfaceLease::with_releaser(dummy_handle, move |_h| {
        counter_clone.fetch_add(1, Ordering::SeqCst);
    }));

    let leased_ref = Arc::clone(&lease);
    let _cloned_handle = leased_ref.clone_handle();
    assert_eq!(release_count.load(Ordering::SeqCst), 0);

    drop(leased_ref);
    assert_eq!(release_count.load(Ordering::SeqCst), 0);

    drop(lease);
    assert_eq!(release_count.load(Ordering::SeqCst), 1);
}

#[test]
fn platform_capturer_rejects_unlinked_backend_cleanly_without_cpu_fallback() {
    assert_eq!(
        PlatformScreenCapturer::compiled_backend(),
        CaptureBackendKind::Unsupported
    );

    let mut capturer = PlatformScreenCapturer::new();
    let err = capturer.start(0, 60).unwrap_err();
    assert!(matches!(err, MediaError::UnsupportedPlatform));

    assert!(matches!(
        capturer.acquire_next_frame(Duration::from_millis(16)),
        Err(MediaError::UnsupportedPlatform)
    ));
    assert_eq!(capturer.current_resolution(), (0, 0));
    assert!(capturer.poll_cursor_shape().is_none());

    // Verify FFI status mapping against zb_native_macos.h and zb_native_win.h.
    assert!(mac_status_to_result(ffi::ZB_MAC_OK).is_ok());
    assert!(matches!(
        mac_status_to_result(ffi::ZB_MAC_ERR_TIMEOUT),
        Err(MediaError::Timeout)
    ));
    assert!(matches!(
        mac_status_to_result(ffi::ZB_MAC_ERR_TCC_DENIED),
        Err(MediaError::DesktopAccessLost)
    ));
    assert!(matches!(
        mac_status_to_result(ffi::ZB_MAC_ERR_DISPLAY_LOST),
        Err(MediaError::DeviceLost(_))
    ));
    assert!(win_status_to_result(ffi::ZB_WIN_OK).is_ok());
    assert!(matches!(
        win_status_to_result(ffi::ZB_WIN_ERR_DEVICE_LOST),
        Err(MediaError::DeviceLost(_))
    ));
    assert!(matches!(
        win_status_to_result(ffi::ZB_WIN_ERR_ACCESS_LOST),
        Err(MediaError::DesktopAccessLost)
    ));
    assert!(matches!(
        win_status_to_result(ffi::ZB_WIN_ERR_TIMEOUT),
        Err(MediaError::Timeout)
    ));
}

#[test]
fn v014_b4_high_refresh_240hz_timeout_and_zero_drift_10k_frames() {
    use zb_capture::CaptureFramePacer;

    // 1. 240Hz capture acquire timeout must stay below one 4.16ms frame period (<= 3 ms).
    let ctrl = ZeroFpsController::new(0);
    assert!(
        ctrl.recommended_acquire_timeout(240) <= Duration::from_millis(3),
        "240Hz acquire timeout must be <= 3 ms"
    );
    assert!(
        ctrl.recommended_acquire_timeout(200) <= Duration::from_millis(3),
        "200Hz acquire timeout must be <= 3 ms"
    );
    assert_eq!(ctrl.recommended_acquire_timeout(144), Duration::from_millis(8));
    assert_eq!(ctrl.recommended_acquire_timeout(60), Duration::from_millis(20));

    // 2. 10,000-frame zero-drift Bresenham pacing for 4K@144Hz and 1080p@240Hz.
    let mut pacer_144 = CaptureFramePacer::for_4k_144hz();
    let total_ns_144: u64 = (0..14_400).map(|_| pacer_144.step_exact_interval_ns()).sum();
    assert_eq!(total_ns_144, 100_000_000_000, "14,400 frames at 144Hz == exact 100.000000000 s");

    let mut pacer_240 = CaptureFramePacer::for_1080p_240hz();
    let total_ns_240: u64 = (0..24_000).map(|_| pacer_240.step_exact_interval_ns()).sum();
    assert_eq!(total_ns_240, 100_000_000_000, "24,000 frames at 240Hz == exact 100.000000000 s");
}
