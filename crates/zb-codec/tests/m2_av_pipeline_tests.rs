use bytes::Bytes;
use std::time::Instant;
use zb_capture::{
    CaptureFramePacer, CapturedFrame, DPB_KEEPALIVE_INTERVAL_MS, FrameEncodeAction,
    IDLE_0FPS_THRESHOLD_MS, IDLE_HEARTBEAT_INTERVAL_MS, MediaError, NativeFrameHandle,
    RefreshRateTarget, T_CAP_BUDGET_4K_US, T_CAP_BUDGET_1080P_US, ZeroFpsConfig, ZeroFpsController,
    ZeroFpsState,
};
use zb_codec::{
    CodecNegotiator, DEFAULT_GDR_CYCLE_FRAMES_LAN, DEFAULT_GDR_CYCLE_FRAMES_WAN,
    DEFAULT_SLICE_COUNT_4K, DEFAULT_SLICE_COUNT_1080P, EncodePipelineScheduler, EncodedSlicePacket,
    EncoderConfig, HardwareVideoEncoder, HighRefreshPreset, LatestFrameQueue, LtrRecoveryHint,
    MAX_DECODE_TO_PRESENT_QUEUE_DEPTH, MediaNegotiationRequest, OFFICE_TEXT_420_FALLBACK_MAX_QP,
    OFFICE_TEXT_444_MAX_QP, OFFICE_TEXT_MIN_QP, PeerMediaCapabilities, RecoveryAction,
    WAN_AUDIO_LOSS_FLOOR_PERMILLE, WanAvCoordinator, Yuv444NegotiationOutcome,
    compute_vbv_buffer_bits, compute_wan_max_frame_bytes,
};
use zb_proto::{
    CGNAT_KEEPALIVE_INTERVAL_SEC, ColorSpace, EncodingProfileMode, FrameTimestamp, HardwareBackend,
    PathProfile, PixelFormat, VideoCodecType,
};

struct MockHardwareEncoder {
    handle_id: u64,
    backend: HardwareBackend,
    init_count: u32,
    config: Option<EncoderConfig>,
    active_profile: Option<PathProfile>,
    last_max_frame_bytes: Option<u32>,
    fail_next_reconfigure_bitrate: bool,
    fail_reconfigure_on_call_number: Option<u32>,
    reconfigure_calls: u32,
}

impl MockHardwareEncoder {
    fn new(handle_id: u64, backend: HardwareBackend) -> Self {
        Self {
            handle_id,
            backend,
            init_count: 0,
            config: None,
            active_profile: None,
            last_max_frame_bytes: None,
            fail_next_reconfigure_bitrate: false,
            fail_reconfigure_on_call_number: None,
            reconfigure_calls: 0,
        }
    }
}

impl HardwareVideoEncoder for MockHardwareEncoder {
    fn backend(&self) -> HardwareBackend {
        self.backend
    }

    fn init_pipeline(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        self.init_count += 1;
        self.config = Some(config.clone());
        self.active_profile = Some(config.path_profile);
        Ok(())
    }

    fn encode_zero_copy(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        mark_ltr_slot: Option<u8>,
        _ltr_recovery: Option<LtrRecoveryHint>,
        on_slice: &mut dyn FnMut(EncodedSlicePacket),
    ) -> Result<(), MediaError> {
        let total_slices = self
            .config
            .as_ref()
            .map_or(DEFAULT_SLICE_COUNT_1080P, |c| c.slice_count);
        for slice_index in 0..total_slices {
            on_slice(EncodedSlicePacket {
                frame_id: frame.timestamp.frame_seq,
                slice_index,
                total_slices,
                is_idr: force_idr,
                is_gdr_intra_refresh: false,
                ltr_marked_slot: mark_ltr_slot,
                encode_finish_us: frame.timestamp.capture_done_us + 900,
                payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x26, 0x01]),
            });
        }
        Ok(())
    }

    fn reconfigure_bitrate(
        &mut self,
        target_kbps: u32,
        max_kbps: u32,
        max_frame_bytes: Option<u32>,
    ) -> Result<(), MediaError> {
        self.reconfigure_calls += 1;
        if self.fail_next_reconfigure_bitrate {
            self.fail_next_reconfigure_bitrate = false;
            return Err(MediaError::Platform {
                code: -1,
                msg: "injected bitrate reconfigure failure".into(),
            });
        }
        if self.fail_reconfigure_on_call_number == Some(self.reconfigure_calls) {
            self.fail_reconfigure_on_call_number = None;
            return Err(MediaError::Platform {
                code: -2,
                msg: "injected second-stage bitrate failure".into(),
            });
        }
        if let Some(cfg) = self.config.as_mut() {
            cfg.bitrate_kbps = target_kbps;
            cfg.max_bitrate_kbps = max_kbps;
        }
        self.last_max_frame_bytes = max_frame_bytes;
        Ok(())
    }

    fn switch_path_profile(&mut self, profile: PathProfile) -> Result<(), MediaError> {
        self.active_profile = Some(profile);
        Ok(())
    }
}

fn make_frame(frame_seq: u64, capture_start_us: u64, capture_done_us: u64, w: u32, h: u32) -> CapturedFrame {
    CapturedFrame {
        handle: NativeFrameHandle::CpuFallback {
            data: core::ptr::null(),
            stride: 0,
            byte_len: 0,
        },
        lease: None,
        width: w,
        height: h,
        format: PixelFormat::Nv12,
        color_space: ColorSpace::Bt709Limited,
        is_hdr: false,
        timestamp: FrameTimestamp {
            capture_start_us,
            capture_done_us,
            encode_done_us: 0,
            frame_seq,
        },
        dirty_rects: Default::default(),
        cursor_included: false,
    }
}

#[test]
fn zero_fps_wan_cgnat_15s_dpb_5s_keepalive_and_instant_wakeup_preserves_encoder() {
    let wan_profile = PathProfile::default();
    let plan = HighRefreshPreset::P1080At60
        .build_validated_plan(
            VideoCodecType::Hevc,
            wan_profile,
            EncodingProfileMode::OfficeTextSharp,
        )
        .expect("1080p60 wan plan");
    let enc = MockHardwareEncoder::new(0xDEAD_BEEF, HardwareBackend::WindowsNvenc);
    let mut scheduler = EncodePipelineScheduler::new(enc, plan.normalized).expect("scheduler");

    // Encode initial active IDR frame.
    let f0 = make_frame(0, 0, 450, 1920, 1080);
    let out0 = scheduler.encode_frame(&f0, &mut |_| {}).expect("frame 0");
    assert!(out0.was_idr);
    assert_eq!(scheduler.encoder().init_count, 1);

    let mut zero_fps = ZeroFpsController::with_path_profile(0, ZeroFpsConfig::default(), wan_profile);
    assert_eq!(
        zero_fps.cgnat_keepalive_interval_us(),
        Some(CGNAT_KEEPALIVE_INTERVAL_SEC * 1_000_000)
    );

    // 2 static frames before 180 ms -> stays in CooldownCheck (requires BOTH >=180 ms AND >=3 frames).
    let d1 = zero_fps.on_frame_observed(60_000, false, false);
    assert_eq!(d1.state, ZeroFpsState::CooldownCheck);
    assert!(d1.keep_encoder_alive);

    let d2 = zero_fps.on_frame_observed(120_000, false, false);
    assert_eq!(d2.state, ZeroFpsState::CooldownCheck);
    assert!(d2.keep_encoder_alive);

    // 3rd static frame at exact IDLE_0FPS_THRESHOLD_MS (180 ms) -> enters Idle0Fps with 0% GPU encode.
    let idle_start_us = IDLE_0FPS_THRESHOLD_MS * 1_000;
    let d3 = zero_fps.on_frame_observed(idle_start_us, false, false);
    assert_eq!(d3.state, ZeroFpsState::Idle0Fps);
    assert_eq!(d3.action, FrameEncodeAction::SkipEncode);
    assert!(d3.keep_encoder_alive);
    assert!(!d3.send_cgnat_keepalive);

    // Advance 30 seconds in 100 ms idle timeout ticks and verify:
    // - 200 ms telemetry heartbeats
    // - 5000 ms DPB Skip/P-frame keepalives
    // - 15000 ms (15 s) CGNAT keepalives
    // - GPU encoder handle never recreated (init_count remains 1)
    let mut heartbeats = 0u64;
    let mut dpb_keepalives = 0u64;
    let mut cgnat_keepalives = 0u64;
    let mut skipped_frames = 0u64;
    let mut seq = 1u64;

    for step in 1..=300u64 {
        let now_us = idle_start_us + step * 100_000; // +100 ms
        let dec = zero_fps.on_capture_timeout(now_us);
        assert_eq!(dec.state, ZeroFpsState::Idle0Fps);
        assert!(dec.keep_encoder_alive);

        if dec.send_idle_heartbeat {
            heartbeats += 1;
        }
        if dec.send_cgnat_keepalive {
            cgnat_keepalives += 1;
        }
        match dec.action {
            FrameEncodeAction::SkipEncode => {
                skipped_frames += 1;
            }
            FrameEncodeAction::EmitDpbKeepaliveFrame => {
                dpb_keepalives += 1;
                let keepalive_frame = make_frame(seq, now_us, now_us + 300, 1920, 1080);
                let out = scheduler
                    .encode_frame(&keepalive_frame, &mut |_| {})
                    .expect("dpb keepalive encode");
                assert!(!out.was_idr, "DPB keepalive is a lightweight Skip/P frame, not IDR");
                seq += 1;
            }
            FrameEncodeAction::EncodeFrame => {
                panic!("must not full-encode during static idle silence");
            }
        }
    }

    // 30_000 ms / 200 ms = 150 heartbeats; / 5000 ms = 6 DPB keepalives; / 15000 ms = 2 CGNAT keepalives.
    assert_eq!(heartbeats, 30_000 / IDLE_HEARTBEAT_INTERVAL_MS);
    assert_eq!(dpb_keepalives, 30_000 / DPB_KEEPALIVE_INTERVAL_MS);
    assert_eq!(cgnat_keepalives, 30 / CGNAT_KEEPALIVE_INTERVAL_SEC);
    assert!(skipped_frames >= 290);
    assert_eq!(zero_fps.stats().total_cgnat_keepalives, 2);
    assert_eq!(scheduler.encoder().handle_id, 0xDEAD_BEEF);
    assert_eq!(scheduler.encoder().init_count, 1);

    // Instant wakeup (< 0.5 ms wall clock) on dirty rect without destroying encoder handle.
    let wake_ts_us = idle_start_us + 30_100_000;
    let wall_start = Instant::now();
    let wake_dec = zero_fps.on_frame_observed(wake_ts_us, true, false);
    let wall_elapsed_us = wall_start.elapsed().as_micros();
    assert_eq!(wake_dec.state, ZeroFpsState::ActiveStreaming);
    assert_eq!(wake_dec.action, FrameEncodeAction::EncodeFrame);
    assert!(wake_dec.woke_from_idle);
    assert!(wake_dec.keep_encoder_alive);
    assert!(
        wall_elapsed_us < 500,
        "wakeup state transition took {wall_elapsed_us} us (>= 500 us budget)"
    );

    let woken_frame = make_frame(seq, wake_ts_us, wake_ts_us + 350, 1920, 1080);
    let woken_out = scheduler
        .encode_frame(&woken_frame, &mut |_| {})
        .expect("woken frame");
    assert!(!woken_out.was_idr, "woken frame should immediately emit a P-frame");
    assert_eq!(scheduler.encoder().handle_id, 0xDEAD_BEEF);
    assert_eq!(scheduler.encoder().init_count, 1);

    // Re-enter idle, then verify cursor move and remote input also wake instantaneously.
    for i in 1..=3u64 {
        let _ = zero_fps.on_capture_timeout(wake_ts_us + i * 70_000);
    }
    assert!(zero_fps.is_idle());
    let cur_wake = zero_fps.on_cursor_move(wake_ts_us + 250_000);
    assert_eq!(cur_wake.state, ZeroFpsState::ActiveStreaming);
    assert!(cur_wake.woke_from_idle);
    assert!(cur_wake.keep_encoder_alive);

    for i in 1..=3u64 {
        let _ = zero_fps.on_capture_timeout(wake_ts_us + 250_000 + i * 70_000);
    }
    assert!(zero_fps.is_idle());
    let input_wake = zero_fps.on_input_activity(wake_ts_us + 500_000);
    assert_eq!(input_wake.state, ZeroFpsState::ActiveStreaming);
    assert!(input_wake.woke_from_idle);
    assert!(input_wake.keep_encoder_alive);

    // Contrast with LAN profile: CGNAT keepalive is NEVER emitted during LAN idle.
    let mut lan_zero = ZeroFpsController::with_path_profile(
        0,
        ZeroFpsConfig::default(),
        PathProfile::Lan { fec_ratio_pct: 5 },
    );
    assert_eq!(lan_zero.cgnat_keepalive_interval_us(), None);
    for i in 1..=3u64 {
        let _ = lan_zero.on_capture_timeout(i * 60_000);
    }
    assert!(lan_zero.is_idle());
    let lan_tick_20s = lan_zero.on_capture_timeout(20_180_000);
    assert!(!lan_tick_20s.send_cgnat_keepalive);
    assert_eq!(lan_zero.stats().total_cgnat_keepalives, 0);
}

#[test]
fn yuv444_office_text_sharp_negotiation_and_android_420_graceful_fallback() {
    let lan = PathProfile::Lan { fec_ratio_pct: 5 };

    // 1. Codec priority matrix: AV1 -> HEVC -> H.264.
    let host_rtx40 = PeerMediaCapabilities::nvenc_ada_rtx40();
    let client_m3 = PeerMediaCapabilities::apple_silicon_m3_plus_client();
    let gaming_req = MediaNegotiationRequest::from_preset(
        HighRefreshPreset::Uhd4KAt144,
        EncodingProfileMode::LowLatencyGaming,
        lan,
    );
    let av1_plan = CodecNegotiator::negotiate(&host_rtx40, &client_m3, &gaming_req)
        .expect("RTX40 + M3+ negotiates AV1");
    assert_eq!(av1_plan.selected_codec, VideoCodecType::Av1);
    assert_eq!(av1_plan.selected_pixel_format, PixelFormat::Nv12);
    assert_eq!(av1_plan.yuv444_outcome, Yuv444NegotiationOutcome::NotRequested);
    assert!(!av1_plan.text_sharpen_hint);
    assert!(av1_plan.hardware_decode_guaranteed);
    assert!(av1_plan.encoder_config.zero_reorder_delay);

    // AV1 encode latency exceeding 1.8 ms gate cleanly falls back to HEVC.
    let mut slow_av1_host = host_rtx40;
    slow_av1_host.av1_encode_us = Some(2_400);
    let hevc_fallback = CodecNegotiator::negotiate(&slow_av1_host, &client_m3, &gaming_req)
        .expect("slow AV1 falls back to HEVC");
    assert_eq!(hevc_fallback.selected_codec, VideoCodecType::Hevc);

    // Legacy H.264-only client cleanly negotiates H.264 capped to 1080p@60.
    let client_legacy = PeerMediaCapabilities::legacy_h264_only();
    let h264_plan = CodecNegotiator::negotiate(&host_rtx40, &client_legacy, &gaming_req)
        .expect("legacy client negotiates H.264");
    assert_eq!(h264_plan.selected_codec, VideoCodecType::H264);
    assert_eq!(h264_plan.encoder_config.width, 1920);
    assert_eq!(h264_plan.encoder_config.height, 1080);
    assert_eq!(h264_plan.encoder_config.fps, 60);
    assert_eq!(h264_plan.encoder_config.slice_count, DEFAULT_SLICE_COUNT_1080P);

    // 2. OfficeTextSharp on hardware 4:4:4 capable peers (NVENC Turing+ -> Apple Silicon Pro/Max).
    let host_turing = PeerMediaCapabilities::nvenc_turing_plus();
    let client_mac_pro = PeerMediaCapabilities::apple_silicon_pro_max();
    let office_req = MediaNegotiationRequest::from_preset(
        HighRefreshPreset::P1080At144,
        EncodingProfileMode::OfficeTextSharp,
        lan,
    );
    let yuv444_plan = CodecNegotiator::negotiate(&host_turing, &client_mac_pro, &office_req)
        .expect("Turing+ + Apple Silicon negotiates YUV444");
    assert_eq!(yuv444_plan.selected_codec, VideoCodecType::Hevc);
    assert_eq!(yuv444_plan.selected_pixel_format, PixelFormat::Yuv444);
    assert_eq!(
        yuv444_plan.yuv444_outcome,
        Yuv444NegotiationOutcome::EnabledHardwareYuv444
    );
    assert!(!yuv444_plan.text_sharpen_hint);
    assert_eq!(yuv444_plan.min_qp, Some(OFFICE_TEXT_MIN_QP));
    assert_eq!(yuv444_plan.max_qp, Some(OFFICE_TEXT_444_MAX_QP));
    assert!(yuv444_plan.hardware_decode_guaranteed);
    assert!(yuv444_plan.encoder_config.zero_reorder_delay);

    // 3. OfficeTextSharp against 4:2:0-only Android SoC:
    //    MUST gracefully fall back to high-bitrate NV12 + text_sharpen_hint = true,
    //    keeping hardware_decode_guaranteed = true (NEVER triggering CPU soft decode!).
    let client_android = PeerMediaCapabilities::android_soc_420_only();
    let android_office = CodecNegotiator::negotiate(&host_turing, &client_android, &office_req)
        .expect("Android 4:2:0-only graceful NV12 fallback");
    assert_eq!(android_office.selected_codec, VideoCodecType::Hevc);
    assert_eq!(android_office.selected_pixel_format, PixelFormat::Nv12);
    assert_eq!(
        android_office.yuv444_outcome,
        Yuv444NegotiationOutcome::FallbackHighBitrateNv12WithSharpen
    );
    assert!(android_office.text_sharpen_hint);
    assert_eq!(android_office.min_qp, Some(OFFICE_TEXT_MIN_QP));
    assert_eq!(android_office.max_qp, Some(OFFICE_TEXT_420_FALLBACK_MAX_QP));
    assert!(android_office.hardware_decode_guaranteed);
    assert!(
        android_office.encoder_config.bitrate_kbps > yuv444_plan.encoder_config.bitrate_kbps,
        "4:2:0 text fallback must boost bitrate for crisp chroma edges"
    );
    assert!(android_office.encoder_config.zero_reorder_delay);
}

#[test]
fn high_refresh_4k144_and_1080p240_validation_pacing_and_depth_1_queue() {
    let lan = PathProfile::Lan { fec_ratio_pct: 5 };
    let wan = PathProfile::default();

    // 1. Validate all 5 presets across LAN and WAN P2P (0 B-frames, exact slices, VBV/max_frame_bytes).
    for preset in HighRefreshPreset::ALL {
        let (w, h) = preset.dimensions();
        let expected_slices = if w > 1920 || h > 1080 {
            DEFAULT_SLICE_COUNT_4K
        } else {
            DEFAULT_SLICE_COUNT_1080P
        };

        let lan_plan = preset
            .build_validated_plan(
                VideoCodecType::Hevc,
                lan,
                EncodingProfileMode::LowLatencyGaming,
            )
            .expect("valid LAN preset");
        assert!(lan_plan.normalized.zero_reorder_delay);
        assert_eq!(lan_plan.normalized.slice_count, expected_slices);
        assert_eq!(lan_plan.max_frame_bytes, None);

        let wan_plan = preset
            .build_validated_plan(
                VideoCodecType::Hevc,
                wan,
                EncodingProfileMode::LowLatencyGaming,
            )
            .expect("valid WAN preset");
        assert!(wan_plan.normalized.zero_reorder_delay);
        assert_eq!(wan_plan.normalized.slice_count, expected_slices);
        assert!(wan_plan.max_frame_bytes.is_some());
    }

    // 2. Verify exact Bresenham zero-drift pacing across 1 full second at 144 Hz and 240 Hz.
    let mut pacer_4k144 = CaptureFramePacer::for_4k_144hz();
    let total_ns_144: u64 = (0..144).map(|_| pacer_4k144.step_exact_interval_ns()).sum();
    assert_eq!(total_ns_144, 1_000_000_000, "144 Hz must have 0 ns drift per second");
    assert_eq!(pacer_4k144.t_cap_budget_us(), T_CAP_BUDGET_4K_US);

    let mut pacer_1080p240 = CaptureFramePacer::for_1080p_240hz();
    let total_ns_240: u64 = (0..240)
        .map(|_| pacer_1080p240.step_exact_interval_ns())
        .sum();
    assert_eq!(total_ns_240, 1_000_000_000, "240 Hz must have 0 ns drift per second");
    assert_eq!(pacer_1080p240.t_cap_budget_us(), T_CAP_BUDGET_1080P_US);

    // 3. Steady-state 4K@144Hz (8 slices) + LatestFrameQueue depth <= 1 under burst load.
    let plan_4k144 = HighRefreshPreset::Uhd4KAt144
        .build_validated_plan(
            VideoCodecType::Hevc,
            lan,
            EncodingProfileMode::LowLatencyGaming,
        )
        .expect("4K144 plan");
    assert_eq!(plan_4k144.normalized.slice_count, 8);
    let mut sched_4k = EncodePipelineScheduler::new(
        MockHardwareEncoder::new(1, HardwareBackend::WindowsNvenc),
        plan_4k144.normalized,
    )
    .expect("4K144 scheduler");
    let mut pacer_4k = CaptureFramePacer::for_4k_144hz();
    let mut queue_4k: LatestFrameQueue<u64> = LatestFrameQueue::new();

    let mut ts_ns = 1_000_000_000u64;
    for seq in 0..72u64 {
        let cap_start_us = ts_ns / 1_000;
        let t_cap = 700 + (seq % 5) * 100; // 700..1100 us (within 1600 us 4K T_cap budget)
        let cap_done_us = cap_start_us + t_cap;
        let os_accumulated = if seq == 20 { 3 } else { 1 };

        let pacing = pacer_4k.on_frame_captured(cap_start_us, cap_done_us, os_accumulated);
        assert!(pacing.should_emit);
        assert!(!pacing.exceeds_t_cap_budget);
        if seq == 20 {
            assert_eq!(pacing.dropped_accumulated_frames, 2);
        }

        let frame = make_frame(seq, cap_start_us, cap_done_us, 3840, 2160);
        let outcome = sched_4k.encode_frame(&frame, &mut |_| {}).expect("4K144 encode");
        assert_eq!(outcome.slices_emitted, 8);

        // Push decoded frame into LatestFrameQueue; consume only every 2nd frame to simulate
        // brief render contention and assert queue depth NEVER exceeds 1.
        queue_4k.push(seq);
        assert!(queue_4k.len() <= MAX_DECODE_TO_PRESENT_QUEUE_DEPTH);
        if seq % 2 == 1 {
            let popped = queue_4k.pop().expect("latest 4K frame");
            assert_eq!(popped, seq);
        }

        ts_ns += RefreshRateTarget::Hz144.nominal_interval_ns();
    }
    assert_eq!(pacer_4k.stats().total_accumulated_os_drops, 2);
    assert_eq!(pacer_4k.histogram().count(), 72);
    assert!(pacer_4k.histogram().p99_us() <= T_CAP_BUDGET_4K_US);
    assert!(queue_4k.dropped_stale_frames() > 0);
    assert!(queue_4k.len() <= MAX_DECODE_TO_PRESENT_QUEUE_DEPTH);

    // 4. Steady-state 1080p@240Hz (4 slices) pacing & histogram telemetry.
    let plan_240 = HighRefreshPreset::P1080At240
        .build_validated_plan(
            VideoCodecType::Hevc,
            lan,
            EncodingProfileMode::LowLatencyGaming,
        )
        .expect("1080p240 plan");
    assert_eq!(plan_240.normalized.slice_count, 4);
    let mut sched_240 = EncodePipelineScheduler::new(
        MockHardwareEncoder::new(2, HardwareBackend::WindowsNvenc),
        plan_240.normalized,
    )
    .expect("1080p240 scheduler");
    let mut pacer_240 = CaptureFramePacer::for_1080p_240hz();
    let mut queue_240: LatestFrameQueue<u64> = LatestFrameQueue::new();

    let mut ts_240_ns = 2_000_000_000u64;
    for seq in 0..120u64 {
        let cap_start_us = ts_240_ns / 1_000;
        let t_cap = 350 + (seq % 4) * 100; // 350..650 us (within 1000 us 1080p T_cap budget)
        let cap_done_us = cap_start_us + t_cap;
        let pacing = pacer_240.on_frame_captured(cap_start_us, cap_done_us, 1);
        assert!(pacing.should_emit);
        assert!(!pacing.exceeds_t_cap_budget);

        let frame = make_frame(seq, cap_start_us, cap_done_us, 1920, 1080);
        let outcome = sched_240
            .encode_frame(&frame, &mut |_| {})
            .expect("1080p240 encode");
        assert_eq!(outcome.slices_emitted, 4);

        queue_240.push(seq);
        assert!(queue_240.len() <= MAX_DECODE_TO_PRESENT_QUEUE_DEPTH);
        let popped = queue_240.pop().expect("latest 240Hz frame");
        assert_eq!(popped, seq);

        ts_240_ns += RefreshRateTarget::Hz240.nominal_interval_ns();
    }
    assert_eq!(pacer_240.histogram().count(), 120);
    assert!(pacer_240.histogram().p99_us() <= T_CAP_BUDGET_1080P_US);
    assert_eq!(queue_240.dropped_stale_frames(), 0);
}

#[test]
fn live_lan_wan_p2p_coordination_ltr_smoothing_and_atomic_rollback() {
    let lan = PathProfile::Lan { fec_ratio_pct: 5 };
    let wan = PathProfile::default();

    let lan_plan = HighRefreshPreset::P1080At144
        .build_validated_plan(
            VideoCodecType::Hevc,
            lan,
            EncodingProfileMode::LowLatencyGaming,
        )
        .expect("1080p144 LAN plan");
    let lan_target_kbps = lan_plan.normalized.bitrate_kbps;
    let lan_max_kbps = lan_plan.normalized.max_bitrate_kbps;

    let mut scheduler = EncodePipelineScheduler::new(
        MockHardwareEncoder::new(7, HardwareBackend::WindowsNvenc),
        lan_plan.normalized,
    )
    .expect("scheduler init");
    let mut coordinator = WanAvCoordinator::from_scheduler(&scheduler, 18_000);

    // Initial LAN state.
    assert_eq!(scheduler.path_profile(), lan);
    assert_eq!(coordinator.last_audio_directive().frame_duration_ms, 5);
    assert_eq!(coordinator.last_audio_directive().jitter_min_ms, 0);
    assert_eq!(coordinator.last_audio_directive().jitter_max_ms, 4);
    assert!(!coordinator.last_audio_directive().enable_inband_fec);

    // 1. Live transition LAN -> WanP2p: LTR enabled, GDR tightened to 8, uplink capped to 18 Mbps,
    //    max_frame_bytes enforced, and paired audio directive switched to 10 ms + FEC + 2..15 ms.
    let wan_summary = coordinator
        .apply_path_profile(&mut scheduler, wan)
        .expect("LAN -> WanP2p transition");
    assert_eq!(wan_summary.previous_profile, lan);
    assert_eq!(wan_summary.active_profile, wan);
    assert!(wan_summary.ltr_enabled);
    assert!(wan_summary.gdr_enabled);
    assert_eq!(wan_summary.gdr_cycle_frames, DEFAULT_GDR_CYCLE_FRAMES_WAN);
    assert_eq!(wan_summary.target_bitrate_kbps, 18_000);
    assert_eq!(
        wan_summary.max_frame_bytes,
        Some(compute_wan_max_frame_bytes(18_000, 144))
    );
    assert_eq!(
        wan_summary.vbv_buffer_bits,
        compute_vbv_buffer_bits(18_000, 144, wan)
    );
    assert_eq!(wan_summary.audio_directive.frame_duration_ms, 10);
    assert!(wan_summary.audio_directive.enable_inband_fec);
    assert!(wan_summary.audio_directive.loss_floor_permille >= WAN_AUDIO_LOSS_FLOOR_PERMILLE);
    assert_eq!(wan_summary.audio_directive.jitter_min_ms, 2);
    assert_eq!(wan_summary.audio_directive.jitter_max_ms, 15);
    assert_eq!(
        wan_summary.audio_directive.nat_keepalive_sec,
        Some(CGNAT_KEEPALIVE_INTERVAL_SEC as u16)
    );

    // 2. Drive LTR marking + ACK + RPSI recovery under WanP2p (zero IDR spike!).
    let out0 = scheduler
        .encode_frame(&make_frame(0, 0, 400, 1920, 1080), &mut |_| {})
        .expect("wan frame 0");
    assert!(out0.was_idr);
    assert_eq!(out0.ltr_marked_slot, Some(0));
    assert!(scheduler.on_ltr_ack(0, 0));

    let out1 = scheduler
        .encode_frame(&make_frame(1, 6_944, 7_344, 1920, 1080), &mut |_| {})
        .expect("wan frame 1");
    assert!(!out1.was_idr);
    assert!(out1.was_gdr_refresh);

    let hint = LtrRecoveryHint {
        corrupted_frame_id: 1,
        fallback_ltr_frame_id: 0,
        fallback_ltr_slot: 0,
    };
    assert_eq!(
        scheduler.on_ltr_recovery_hint(hint),
        RecoveryAction::UseLtrFallback(hint)
    );
    let out2 = scheduler
        .encode_frame(&make_frame(2, 13_888, 14_288, 1920, 1080), &mut |_| {})
        .expect("wan ltr recovery frame");
    assert!(!out2.was_idr, "WanP2p RPSI recovery MUST NOT trigger IDR spike");
    assert_eq!(out2.used_ltr_recovery, Some(hint));
    assert_eq!(scheduler.stats().idr_frames, 1);

    // 3. Uplink smoothing & adaptive ladder checks.
    let reduced = coordinator
        .apply_wan_uplink_estimate(&mut scheduler, 12_000)
        .expect("fast cut to 12 Mbps");
    assert_eq!(reduced, 12_000);
    assert_eq!(scheduler.config().bitrate_kbps, 12_000);
    assert_eq!(
        scheduler.encoder().last_max_frame_bytes,
        Some(compute_wan_max_frame_bytes(12_000, 144))
    );
    let ramped = coordinator
        .apply_wan_uplink_estimate(&mut scheduler, 20_000)
        .expect("damped upward ramp");
    assert_eq!(ramped, 14_000, "upward ramp must damp by 25% to avoid QP breathing");

    assert_eq!(
        WanAvCoordinator::recommend_adaptive_ladder(3840, 2160, 144, 28_000),
        (3840, 2160, 60)
    );
    assert_eq!(
        WanAvCoordinator::recommend_adaptive_ladder(3840, 2160, 144, 15_000),
        (2560, 1440, 60)
    );
    assert_eq!(
        WanAvCoordinator::recommend_adaptive_ladder(1920, 1080, 144, 7_000),
        (1280, 720, 60)
    );
    assert_eq!(
        WanAvCoordinator::recommend_adaptive_ladder(1920, 1080, 60, 2_500),
        (1280, 720, 30)
    );

    // 4. Atomic rollback test A: inject reconfigure_bitrate failure inside scheduler.switch_path_profile.
    scheduler.encoder_mut().fail_next_reconfigure_bitrate = true;
    let direct_err = scheduler.switch_path_profile(lan).unwrap_err();
    assert!(matches!(direct_err, MediaError::Platform { code: -1, .. }));
    assert_eq!(
        scheduler.path_profile(),
        wan,
        "scheduler.config.path_profile must NOT mutate when reconfigure_bitrate fails"
    );
    assert_eq!(
        scheduler.encoder().active_profile,
        Some(wan),
        "underlying encoder profile must be rolled back on reconfigure_bitrate error"
    );

    // 5. Atomic rollback test B: inject failure on 2nd reconfigure_bitrate (bitrate step) inside
    //    WanAvCoordinator::apply_path_profile -> BOTH scheduler & coordinator roll back cleanly.
    let pre_calls = scheduler.encoder().reconfigure_calls;
    scheduler.encoder_mut().fail_reconfigure_on_call_number = Some(pre_calls + 2);
    let coord_err = coordinator.apply_path_profile(&mut scheduler, lan).unwrap_err();
    assert!(matches!(coord_err, MediaError::Platform { code: -2, .. }));
    assert_eq!(scheduler.path_profile(), wan);
    assert_eq!(scheduler.config().bitrate_kbps, 14_000);
    assert_eq!(coordinator.active_profile(), wan);
    assert_eq!(coordinator.last_audio_directive().frame_duration_ms, 10);

    // 6. Clean transition back to LAN restores burst headroom & 5 ms / 0..4 ms audio directive.
    let lan_summary = coordinator
        .apply_path_profile(&mut scheduler, lan)
        .expect("WanP2p -> LAN transition");
    assert_eq!(lan_summary.active_profile, lan);
    assert_eq!(lan_summary.max_frame_bytes, None);
    assert_eq!(lan_summary.target_bitrate_kbps, lan_target_kbps);
    assert_eq!(lan_summary.max_bitrate_kbps, lan_max_kbps);
    assert_eq!(lan_summary.gdr_cycle_frames, DEFAULT_GDR_CYCLE_FRAMES_LAN);
    assert_eq!(lan_summary.audio_directive.frame_duration_ms, 5);
    assert!(!lan_summary.audio_directive.enable_inband_fec);
    assert_eq!(lan_summary.audio_directive.loss_floor_permille, 0);
    assert_eq!(lan_summary.audio_directive.jitter_min_ms, 0);
    assert_eq!(lan_summary.audio_directive.jitter_max_ms, 4);
    assert_eq!(lan_summary.audio_directive.nat_keepalive_sec, None);
}

#[test]
fn v014_b4_1080p240_and_4k144_apple_silicon_negotiation_and_wan_ladder() {
    let lan = PathProfile::Lan { fec_ratio_pct: 5 };
    let host_rtx40 = PeerMediaCapabilities::nvenc_ada_rtx40();
    let client_m3 = PeerMediaCapabilities::apple_silicon_m3_plus_client();

    // 1. 1080p@240Hz negotiation on RTX 40 + Apple Silicon M3+ must stay at 240fps, 4 slices, 0 B-frame.
    let req_240 = MediaNegotiationRequest::from_preset(
        HighRefreshPreset::P1080At240,
        EncodingProfileMode::LowLatencyGaming,
        lan,
    );
    let plan_240 = CodecNegotiator::negotiate(&host_rtx40, &client_m3, &req_240)
        .expect("RTX40 + M3+ negotiates 1080p@240");
    assert_eq!(plan_240.encoder_config.width, 1920);
    assert_eq!(plan_240.encoder_config.height, 1080);
    assert_eq!(plan_240.encoder_config.fps, 240);
    assert_eq!(plan_240.encoder_config.slice_count, DEFAULT_SLICE_COUNT_1080P);
    assert!(plan_240.encoder_config.zero_reorder_delay);
    assert!(plan_240.hardware_decode_guaranteed);

    // 2. Smooth 240 -> 144 -> 120 -> 60 -> 30 WAN adaptive ladder for 1080p@240.
    assert_eq!(
        WanAvCoordinator::recommend_adaptive_ladder(1920, 1080, 240, 30_000),
        (1920, 1080, 240)
    );
    assert_eq!(
        WanAvCoordinator::recommend_adaptive_ladder(1920, 1080, 240, 24_000),
        (1920, 1080, 144)
    );
    assert_eq!(
        WanAvCoordinator::recommend_adaptive_ladder(1920, 1080, 240, 20_000),
        (1920, 1080, 120)
    );
    assert_eq!(
        WanAvCoordinator::recommend_adaptive_ladder(1920, 1080, 240, 15_000),
        (1920, 1080, 60)
    );
}
