use bytes::Bytes;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use zb_capture::{CapturedFrame, MediaError, NativeFrameHandle};
use zb_codec::{
    BackendLadder, CPU_FALLBACK_MAX_FPS, CPU_FALLBACK_MAX_HEIGHT, CPU_FALLBACK_MAX_THREADS,
    CPU_FALLBACK_MAX_WIDTH, DEFAULT_SLICE_COUNT_4K, DEFAULT_SLICE_COUNT_1080P,
    EncodePipelineScheduler, EncodedSlicePacket, EncoderConfig, HardwareVideoEncoder,
    LatestFrameQueue, LtrRecoveryHint, MACOS_ENCODER_LADDER, MAX_DECODE_TO_PRESENT_QUEUE_DEPTH,
    RecoveryAction, SoftwareFallbackLimiter, TDR_MAX_BACKOFF_MS, TargetPlatform, TdrPhase,
    TdrRecoveryState, WINDOWS_ENCODER_LADDER, default_low_latency_config,
    validate_low_latency_config,
};
use zb_proto::{
    ColorSpace, FrameTimestamp, HardwareBackend, PathProfile, PixelFormat, VideoCodecType,
};

struct RecordingHardwareEncoder {
    backend: HardwareBackend,
    config: Option<EncoderConfig>,
    last_max_frame_bytes: Option<u32>,
    last_path_profile: Option<PathProfile>,
    encoded_calls: Vec<(u64, bool, Option<u8>, Option<LtrRecoveryHint>)>,
}

impl RecordingHardwareEncoder {
    fn new(backend: HardwareBackend) -> Self {
        Self {
            backend,
            config: None,
            last_max_frame_bytes: None,
            last_path_profile: None,
            encoded_calls: Vec::new(),
        }
    }
}

impl HardwareVideoEncoder for RecordingHardwareEncoder {
    fn backend(&self) -> HardwareBackend {
        self.backend
    }

    fn init_pipeline(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        self.config = Some(config.clone());
        self.last_path_profile = Some(config.path_profile);
        Ok(())
    }

    fn encode_zero_copy(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        mark_ltr_slot: Option<u8>,
        ltr_recovery: Option<LtrRecoveryHint>,
        on_slice: &mut dyn FnMut(EncodedSlicePacket),
    ) -> Result<(), MediaError> {
        self.encoded_calls.push((
            frame.timestamp.frame_seq,
            force_idr,
            mark_ltr_slot,
            ltr_recovery,
        ));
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
                encode_finish_us: frame.timestamp.capture_done_us + 800,
                payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x26]),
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
        if let Some(cfg) = self.config.as_mut() {
            cfg.bitrate_kbps = target_kbps;
            cfg.max_bitrate_kbps = max_kbps;
        }
        self.last_max_frame_bytes = max_frame_bytes;
        Ok(())
    }

    fn switch_path_profile(&mut self, profile: PathProfile) -> Result<(), MediaError> {
        self.last_path_profile = Some(profile);
        Ok(())
    }
}

fn make_frame(frame_seq: u64, width: u32, height: u32) -> CapturedFrame {
    CapturedFrame {
        handle: NativeFrameHandle::CpuFallback {
            data: core::ptr::null(),
            stride: 0,
            byte_len: 0,
        },
        lease: None,
        width,
        height,
        format: PixelFormat::Nv12,
        color_space: ColorSpace::Bt709Limited,
        is_hdr: false,
        timestamp: FrameTimestamp {
            capture_start_us: frame_seq * 16_666,
            capture_done_us: frame_seq * 16_666 + 400,
            encode_done_us: 0,
            frame_seq,
        },
        dirty_rects: Default::default(),
        cursor_included: false,
    }
}

#[test]
fn config_guard_strictly_rejects_b_frames_and_enforces_slices() {
    let mut cfg = default_low_latency_config(
        1920,
        1080,
        60,
        VideoCodecType::Hevc,
        PathProfile::Lan { fec_ratio_pct: 10 },
    );

    // 0 B-frames iron law: `zero_reorder_delay = false` MUST be rejected.
    cfg.zero_reorder_delay = false;
    let err = validate_low_latency_config(&cfg).unwrap_err();
    assert!(matches!(err, MediaError::EncoderInitFailed(_)));

    // Restore zero_reorder_delay and test default slice enforcement when slice_count == 0.
    cfg.zero_reorder_delay = true;
    cfg.slice_count = 0;
    let plan_1080 = validate_low_latency_config(&cfg).expect("valid 1080p config");
    assert_eq!(plan_1080.normalized.slice_count, DEFAULT_SLICE_COUNT_1080P);
    assert!(plan_1080.max_frame_bytes.is_none());

    // 4K defaults to 8 slices and WanP2p enforces tight max_frame_bytes.
    let mut cfg_4k = default_low_latency_config(
        3840,
        2160,
        144,
        VideoCodecType::Hevc,
        PathProfile::default(),
    );
    cfg_4k.slice_count = 0;
    let plan_4k = validate_low_latency_config(&cfg_4k).expect("valid 4K config");
    assert_eq!(plan_4k.normalized.slice_count, DEFAULT_SLICE_COUNT_4K);
    assert!(plan_4k.max_frame_bytes.is_some());
}

#[test]
fn software_fallback_limiter_clamps_4k60_to_1080p30_and_4_threads() {
    let limiter = SoftwareFallbackLimiter::locked_defaults();
    let cfg_4k60 = default_low_latency_config(
        3840,
        2160,
        60,
        VideoCodecType::H264,
        PathProfile::Lan { fec_ratio_pct: 10 },
    );

    // Hardware backend passes through untouched.
    let hw = limiter.apply(HardwareBackend::WindowsNvenc, &cfg_4k60, 16);
    assert!(!hw.was_clamped);
    assert_eq!(hw.config.width, 3840);
    assert_eq!(hw.config.height, 2160);
    assert_eq!(hw.config.fps, 60);

    // SoftwareFallback is strictly clamped to <= 1920x1080, <= 30fps, <= 4 threads.
    let sw = limiter.apply(HardwareBackend::SoftwareFallback, &cfg_4k60, 16);
    assert!(sw.was_clamped);
    assert_eq!(sw.config.width, CPU_FALLBACK_MAX_WIDTH);
    assert_eq!(sw.config.height, CPU_FALLBACK_MAX_HEIGHT);
    assert_eq!(sw.config.fps, CPU_FALLBACK_MAX_FPS);
    assert_eq!(sw.max_threads, CPU_FALLBACK_MAX_THREADS);
    assert!(sw.config.zero_reorder_delay);
    assert!(limiter
        .validate(HardwareBackend::SoftwareFallback, &sw.config, sw.max_threads)
        .is_ok());

    // Unclamped 4K60 config fails strict validation for SoftwareFallback.
    assert!(limiter
        .validate(HardwareBackend::SoftwareFallback, &cfg_4k60, 8)
        .is_err());
}

#[test]
fn scheduler_ltr_recovery_avoids_idr_spike_and_switches_path_profile() {
    let cfg = default_low_latency_config(
        1920,
        1080,
        60,
        VideoCodecType::Hevc,
        PathProfile::default(), // WanP2p with LTR enabled
    );
    let enc = RecordingHardwareEncoder::new(HardwareBackend::WindowsNvenc);
    let mut scheduler = EncodePipelineScheduler::new(enc, cfg).expect("scheduler init");

    // Frame 0: initial IDR, automatically marked into LTR Slot 0.
    let mut slices = Vec::new();
    let out0 = scheduler
        .encode_frame(&make_frame(0, 1920, 1080), &mut |s| slices.push(s))
        .expect("encode frame 0");
    assert!(out0.was_idr);
    assert_eq!(out0.slices_emitted, 4);
    assert_eq!(out0.ltr_marked_slot, Some(0));
    assert_eq!(slices.len(), 4);

    // Client ACKs LTR Slot 0 for frame 0.
    assert!(scheduler.on_ltr_ack(0, 0));

    // Normal P-frames advance GDR wave without IDR spikes.
    let mut saw_gdr = false;
    for seq in 1..=5 {
        let out = scheduler
            .encode_frame(&make_frame(seq, 1920, 1080), &mut |_| {})
            .expect("encode p-frame");
        assert!(!out.was_idr);
        if out.was_gdr_refresh {
            saw_gdr = true;
        }
    }
    assert!(saw_gdr);

    // Simulate unrecoverable packet loss on frame 5 -> client sends RPSI referencing LTR Slot 0.
    let hint = LtrRecoveryHint {
        corrupted_frame_id: 5,
        fallback_ltr_frame_id: 0,
        fallback_ltr_slot: 0,
    };
    let action = scheduler.on_ltr_recovery_hint(hint);
    assert_eq!(action, RecoveryAction::UseLtrFallback(hint));

    // Frame 6 recovers via LTR Slot 0 with ZERO IDR spike!
    let out6 = scheduler
        .encode_frame(&make_frame(6, 1920, 1080), &mut |_| {})
        .expect("encode ltr recovery frame");
    assert!(!out6.was_idr);
    assert_eq!(out6.used_ltr_recovery, Some(hint));
    assert_eq!(scheduler.stats().idr_frames, 1);
    assert_eq!(scheduler.stats().ltr_recovery_frames, 1);

    // Switch dynamically from WanP2p to Lan and back to WanP2p.
    let lan = PathProfile::Lan { fec_ratio_pct: 5 };
    scheduler.switch_path_profile(lan).expect("switch to LAN");
    assert_eq!(scheduler.path_profile(), lan);
    assert_eq!(scheduler.encoder().last_max_frame_bytes, None);

    let wan = PathProfile::default();
    scheduler.switch_path_profile(wan).expect("switch to WAN");
    assert_eq!(scheduler.path_profile(), wan);
    assert!(scheduler.encoder().last_max_frame_bytes.is_some());
}

#[test]
fn latest_frame_queue_drops_stale_frames_and_caps_depth_at_1() {
    struct DropTrackedFrame {
        id: u64,
        dropped_counter: Arc<AtomicUsize>,
    }

    impl Drop for DropTrackedFrame {
        fn drop(&mut self) {
            self.dropped_counter.fetch_add(1, Ordering::SeqCst);
        }
    }

    let dropped_counter = Arc::new(AtomicUsize::new(0));
    let mut queue = LatestFrameQueue::new();
    assert_eq!(queue.capacity(), MAX_DECODE_TO_PRESENT_QUEUE_DEPTH);
    assert_eq!(queue.capacity(), 1);
    assert!(queue.is_empty());

    // Push frame 1 -> depth = 1, 0 stale drops.
    let dropped_1 = queue.push(DropTrackedFrame {
        id: 1,
        dropped_counter: Arc::clone(&dropped_counter),
    });
    assert!(!dropped_1);
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.dropped_stale_frames(), 0);
    assert_eq!(dropped_counter.load(Ordering::SeqCst), 0);

    // Push frame 2 while frame 1 is still unconsumed -> frame 1 is dropped IMMEDIATELY!
    let dropped_2 = queue.push(DropTrackedFrame {
        id: 2,
        dropped_counter: Arc::clone(&dropped_counter),
    });
    assert!(dropped_2);
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.dropped_stale_frames(), 1);
    assert_eq!(dropped_counter.load(Ordering::SeqCst), 1);

    // Push frame 3 -> frame 2 dropped immediately; depth remains strictly 1.
    let dropped_3 = queue.push(DropTrackedFrame {
        id: 3,
        dropped_counter: Arc::clone(&dropped_counter),
    });
    assert!(dropped_3);
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.dropped_stale_frames(), 2);
    assert_eq!(dropped_counter.load(Ordering::SeqCst), 2);

    // Pop returns ONLY the latest frame (id == 3).
    let popped = queue.pop().expect("latest frame present");
    assert_eq!(popped.id, 3);
    assert_eq!(queue.len(), 0);
    assert!(queue.pop().is_none());
    drop(popped);
    assert_eq!(dropped_counter.load(Ordering::SeqCst), 3);

    // Verify SPSC cross-thread split preserves monotonicity and drops stale frames safely.
    let (mut tx, mut rx) = LatestFrameQueue::<u64>::new().split();
    let producer = thread::spawn(move || {
        for i in 1..=2_000u64 {
            tx.push(i);
        }
        tx.stats()
    });
    let consumer = thread::spawn(move || {
        let mut last = 0u64;
        let mut received = 0u64;
        for _ in 0..50_000 {
            if let Some(v) = rx.pop() {
                assert!(v > last, "frames must remain strictly monotonic");
                last = v;
                received += 1;
                if v == 2_000 {
                    break;
                }
            } else {
                thread::yield_now();
            }
        }
        (received, rx.stats())
    });

    let p_stats = producer.join().expect("producer join");
    let (received, c_stats) = consumer.join().expect("consumer join");
    assert_eq!(p_stats.pushed_frames, 2_000);
    assert!(received >= 1);
    assert!(c_stats.current_depth <= MAX_DECODE_TO_PRESENT_QUEUE_DEPTH);
    assert_eq!(
        c_stats.popped_frames + c_stats.dropped_stale_frames + c_stats.current_depth as u64,
        2_000
    );
}

#[test]
fn backend_ladder_and_tdr_exponential_backoff_under_300ms() {
    assert_eq!(
        WINDOWS_ENCODER_LADDER,
        &[
            HardwareBackend::WindowsNvenc,
            HardwareBackend::WindowsAmf,
            HardwareBackend::WindowsIntelVpl,
            HardwareBackend::WindowsMediaFoundation,
            HardwareBackend::SoftwareFallback,
        ]
    );
    assert_eq!(
        MACOS_ENCODER_LADDER,
        &[
            HardwareBackend::MacOsVideoToolbox,
            HardwareBackend::SoftwareFallback,
        ]
    );

    // Windows ladder walks NVENC -> AMF -> Intel VPL -> MF -> capped SoftwareFallback.
    let mut win_ladder = BackendLadder::for_platform(TargetPlatform::Windows);
    let cfg_4k60 = default_low_latency_config(
        3840,
        2160,
        60,
        VideoCodecType::Hevc,
        PathProfile::Lan { fec_ratio_pct: 10 },
    );
    let mut visited = Vec::new();
    let ((), chosen, limited) = win_ladder
        .select_with(&cfg_4k60, 12, |backend, _cfg| {
            visited.push(backend);
            if backend == HardwareBackend::SoftwareFallback {
                Ok(())
            } else {
                Err(MediaError::EncoderInitFailed(format!("{backend:?} missing")))
            }
        })
        .expect("fallback succeeds");
    assert_eq!(visited, WINDOWS_ENCODER_LADDER);
    assert_eq!(chosen, HardwareBackend::SoftwareFallback);
    assert!(win_ladder.is_software_fallback());
    assert!(limited.was_clamped);
    assert_eq!(limited.config.width, CPU_FALLBACK_MAX_WIDTH);
    assert_eq!(limited.config.height, CPU_FALLBACK_MAX_HEIGHT);
    assert_eq!(limited.config.fps, CPU_FALLBACK_MAX_FPS);
    assert_eq!(limited.max_threads, CPU_FALLBACK_MAX_THREADS);

    // macOS ladder prefers VideoToolbox first.
    let mut mac_ladder = BackendLadder::for_platform(TargetPlatform::MacOs);
    let ((), mac_chosen, mac_limited) = mac_ladder
        .select_with(&cfg_4k60, 8, |backend, _| {
            assert_eq!(backend, HardwareBackend::MacOsVideoToolbox);
            Ok(())
        })
        .expect("macOS VT init");
    assert_eq!(mac_chosen, HardwareBackend::MacOsVideoToolbox);
    assert!(!mac_limited.was_clamped);

    // TDR exponential backoff strictly stays <= 300 ms and resets cleanly on rebuild success.
    let mut tdr = TdrRecoveryState::new();
    assert_eq!(tdr.phase(), TdrPhase::Healthy);
    assert!(tdr.on_media_error(&MediaError::Timeout, 1_000).is_none());

    let expected_backoffs = [25u64, 50, 100, 200, 300, 300];
    let mut now_us = 1_000_000u64;
    for (idx, &expected_ms) in expected_backoffs.iter().enumerate() {
        let phase = tdr
            .on_media_error(&MediaError::DeviceLost(0x887A_0005), now_us)
            .expect("DeviceLost triggers TDR");
        match phase {
            TdrPhase::ScheduledRebuild {
                attempt,
                ready_at_us,
                backoff_ms,
            } => {
                assert_eq!(attempt, (idx + 1) as u32);
                assert_eq!(backoff_ms, expected_ms);
                assert!(backoff_ms <= TDR_MAX_BACKOFF_MS);
                assert!(!tdr.is_rebuild_due(ready_at_us - 1));
                assert!(tdr.is_rebuild_due(ready_at_us));
                now_us = ready_at_us;
            }
            other => panic!("expected ScheduledRebuild, got {other:?}"),
        }
    }

    // 7th consecutive failure exhausts retries cleanly.
    let exhausted = tdr
        .on_media_error(&MediaError::DeviceLost(0x887A_0005), now_us)
        .expect("exhausted");
    assert!(matches!(exhausted, TdrPhase::Exhausted { attempts: 7, .. }));

    // Rebuild recovery resets back to Healthy.
    tdr.on_rebuild_succeeded();
    assert_eq!(tdr.phase(), TdrPhase::Healthy);
    assert_eq!(tdr.consecutive_failures(), 0);
    assert_eq!(tdr.total_recoveries(), 1);
}
