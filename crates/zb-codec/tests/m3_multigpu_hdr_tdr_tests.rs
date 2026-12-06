//! Milestone 3 M3-T2 integration & unit test suite:
//! - Multi-vendor hardware encoder fallback ladder (`Nvenc -> Amf -> IntelVpl -> MF -> CpuFallback`)
//! - Strict `CpuFallback` last-resort resource caps (`<= 1080p / 30fps / 4 cores / 0 B-frame`)
//! - HDR10 (ST.2084 PQ / BT.2020) -> SDR (BT.709) ACES Filmic & Extended Reinhard tone mapping
//! - GPU TDR (`<= 300 ms`) 4-phase leak-free self-healing, forced IDR, storm circuit breaker,
//!   and live resolution/HDR/YUV444 hot reset.

use std::cell::Cell;
use std::rc::Rc;
use zb_capture::MediaError;
use zb_codec::{
    ANDROID_DECODE_HARDWARE_ORDER, BT2020_TO_BT709_MATRIX, CPU_FALLBACK_MAX_FPS,
    CPU_FALLBACK_MAX_HEIGHT, CPU_FALLBACK_MAX_THREADS, CPU_FALLBACK_MAX_WIDTH, CpuFallbackCaps,
    DEFAULT_SDR_TARGET_PEAK_NITS, EncoderConfig, FULL_RECOVERY_STAGES, FallbackRole,
    HRESULT_DXGI_ERROR_DEVICE_REMOVED, HRESULT_DXGI_ERROR_DEVICE_RESET, HdrPipelineDecision,
    HdrTonemapConfig, HotResetPipelineHooks, MACOS_ENCODE_FALLBACK_ORDER,
    MultiVendorFallbackChain, PQ_PEAK_LUMINANCE_NITS, RecoveryStage, RecoveryTrigger,
    TDR_CIRCUIT_COOLDOWN_US, TDR_RECOVERY_BUDGET_US, TDR_STORM_MAX_EVENTS, TargetPlatform,
    TdrRecoveryCoordinator, ToneMapOperator, WINDOWS_ENCODE_FALLBACK_ORDER,
    bt2020_to_bt709_linear, default_low_latency_config, linear_to_bt709_oetf, pq_eotf_nits,
    pq_oetf_from_nits, tonemap_aces_filmic_scalar, tonemap_hdr10_pq_rgb_to_sdr_bt709,
    tonemap_reinhard_scalar,
};
use zb_proto::{ColorSpace, HardwareBackend, PathProfile, PixelFormat, VideoCodecType};

fn make_4k_hdr_144_config() -> EncoderConfig {
    let mut cfg = default_low_latency_config(
        3840,
        2160,
        144,
        VideoCodecType::Hevc,
        PathProfile::Lan { fec_ratio_pct: 5 },
    );
    cfg.pixel_format = PixelFormat::P010;
    cfg.enable_10bit = true;
    cfg
}

// ============================================================================
// 1. Multi-Vendor Hardware Fallback Chain & Last-Resort Capped CpuFallback
// ============================================================================

#[test]
fn windows_fallback_chain_probes_strict_order_and_stops_on_first_hw_success() {
    assert_eq!(
        WINDOWS_ENCODE_FALLBACK_ORDER,
        &[
            HardwareBackend::WindowsNvenc,
            HardwareBackend::WindowsAmf,
            HardwareBackend::WindowsIntelVpl,
            HardwareBackend::WindowsMediaFoundation,
            HardwareBackend::SoftwareFallback,
        ]
    );

    let cfg = make_4k_hdr_144_config();

    // Case A: NVENC fails -> AMD AMF succeeds (IntelVpl, MF, and CpuFallback must NEVER run).
    let mut chain = MultiVendorFallbackChain::for_host_encode(TargetPlatform::Windows);
    let mut probed = Vec::new();
    let report = chain
        .probe_and_select(&cfg, 16, |backend, effective| {
            probed.push(backend);
            if backend == HardwareBackend::WindowsAmf {
                // Hardware backend passes through 4K@144 10-bit uncapped.
                assert_eq!(effective.config.width, 3840);
                assert_eq!(effective.config.height, 2160);
                assert_eq!(effective.config.fps, 144);
                assert!(effective.config.enable_10bit);
                assert!(!effective.was_clamped);
                Ok("amf-session")
            } else {
                Err(MediaError::EncoderInitFailed(format!("{backend:?} unavailable")))
            }
        })
        .expect("AMF fallback should succeed");

    assert_eq!(
        probed,
        vec![HardwareBackend::WindowsNvenc, HardwareBackend::WindowsAmf]
    );
    assert_eq!(report.selected_backend, HardwareBackend::WindowsAmf);
    assert!(!report.is_degraded_cpu_fallback);
    assert!(report.degradation_warning.is_none());
    assert!(!chain.hardware_exhausted());

    // Case B: NVENC + AMF fail -> Intel oneVPL succeeds.
    chain.reset_to_hardware_primary();
    probed.clear();
    let report_vpl = chain
        .probe_and_select(&cfg, 16, |backend, _| {
            probed.push(backend);
            if backend == HardwareBackend::WindowsIntelVpl {
                Ok("vpl-session")
            } else {
                Err(MediaError::EncoderInitFailed("no hw".into()))
            }
        })
        .expect("Intel VPL should succeed");
    assert_eq!(
        probed,
        vec![
            HardwareBackend::WindowsNvenc,
            HardwareBackend::WindowsAmf,
            HardwareBackend::WindowsIntelVpl,
        ]
    );
    assert_eq!(report_vpl.selected_backend, HardwareBackend::WindowsIntelVpl);
    assert!(!report_vpl.is_degraded_cpu_fallback);

    // Case C: NVENC + AMF + IntelVpl fail -> MediaFoundation HW MFT succeeds.
    chain.reset_to_hardware_primary();
    probed.clear();
    let report_mf = chain
        .probe_and_select(&cfg, 16, |backend, _| {
            probed.push(backend);
            if backend == HardwareBackend::WindowsMediaFoundation {
                Ok("mf-hw-session")
            } else {
                Err(MediaError::EncoderInitFailed("no hw".into()))
            }
        })
        .expect("MediaFoundation HW MFT should succeed");
    assert_eq!(
        probed,
        vec![
            HardwareBackend::WindowsNvenc,
            HardwareBackend::WindowsAmf,
            HardwareBackend::WindowsIntelVpl,
            HardwareBackend::WindowsMediaFoundation,
        ]
    );
    assert_eq!(
        report_mf.selected_backend,
        HardwareBackend::WindowsMediaFoundation
    );
    assert!(!report_mf.is_degraded_cpu_fallback);
}

#[test]
fn cpu_fallback_triggers_only_after_all_hw_fail_and_enforces_hard_caps() {
    let cfg = make_4k_hdr_144_config();
    let mut chain = MultiVendorFallbackChain::for_host_encode(TargetPlatform::Windows);
    let mut probed = Vec::new();

    let report = chain
        .probe_and_select(&cfg, 32, |backend, effective| {
            probed.push(backend);
            if backend == HardwareBackend::SoftwareFallback {
                assert_eq!(effective.config.width, CPU_FALLBACK_MAX_WIDTH);
                assert_eq!(effective.config.height, CPU_FALLBACK_MAX_HEIGHT);
                assert_eq!(effective.config.fps, CPU_FALLBACK_MAX_FPS);
                assert_eq!(effective.max_threads, CPU_FALLBACK_MAX_THREADS);
                assert!(effective.config.zero_reorder_delay);
                assert!(!effective.config.enable_10bit);
                assert_eq!(effective.config.pixel_format, PixelFormat::Nv12);
                assert!(effective.was_clamped);
                Ok("cpu-fallback-session")
            } else {
                Err(MediaError::EncoderInitFailed(format!("{backend:?} failed")))
            }
        })
        .expect("last-resort capped CpuFallback should succeed when all HW fail");

    assert_eq!(probed, WINDOWS_ENCODE_FALLBACK_ORDER);
    assert_eq!(report.selected_backend, HardwareBackend::SoftwareFallback);
    assert!(report.is_degraded_cpu_fallback);
    assert!(report.degradation_warning.is_some());
    assert!(chain.hardware_exhausted());
    assert_eq!(report.probe_trace.len(), 5);
    const {
        assert!(CpuFallbackCaps::LOCKED.max_width == 1920);
        assert!(CpuFallbackCaps::LOCKED.max_height == 1080);
        assert!(CpuFallbackCaps::LOCKED.max_fps == 30);
        assert!(CpuFallbackCaps::LOCKED.max_threads == 4);
        assert!(CpuFallbackCaps::LOCKED.zero_reorder_delay);
    }
}

#[test]
fn macos_and_android_ladders_enforce_platform_rules_and_reject_bframes() {
    assert_eq!(
        MACOS_ENCODE_FALLBACK_ORDER,
        &[
            HardwareBackend::MacOsVideoToolbox,
            HardwareBackend::SoftwareFallback,
        ]
    );
    assert_eq!(
        ANDROID_DECODE_HARDWARE_ORDER,
        &[HardwareBackend::AndroidMediaCodec]
    );

    // B-frame config must be rejected before probing ANY backend.
    let mut bad_cfg = make_4k_hdr_144_config();
    bad_cfg.zero_reorder_delay = false;
    let mut mac_chain = MultiVendorFallbackChain::for_host_encode(TargetPlatform::MacOs);
    let mut probe_count = 0usize;
    let err = mac_chain
        .probe_and_select(&bad_cfg, 8, |_, _| {
            probe_count += 1;
            Ok(())
        })
        .expect_err("B-frames must be rejected");
    assert_eq!(probe_count, 0);
    assert!(matches!(err, MediaError::EncoderInitFailed(_)));

    // Android client decode NEVER degrades to SoftwareFallback.
    let good_cfg = default_low_latency_config(
        1920,
        1080,
        120,
        VideoCodecType::Hevc,
        PathProfile::Lan { fec_ratio_pct: 5 },
    );
    let mut android_dec = MultiVendorFallbackChain::for_client_decode(TargetPlatform::Android);
    assert_eq!(android_dec.role(), FallbackRole::ClientDecode);
    assert_eq!(mac_chain.role(), FallbackRole::HostEncode);
    let mut android_probed = Vec::new();
    let dec_err = android_dec
        .probe_and_select(&good_cfg, 4, |backend, _| {
            android_probed.push(backend);
            Err::<(), _>(MediaError::DecoderInitFailed("AMediaCodec failed".into()))
        })
        .expect_err("Android client decode must fail instead of falling back to CPU");
    assert_eq!(android_probed, vec![HardwareBackend::AndroidMediaCodec]);
    assert!(matches!(dec_err, MediaError::DecoderInitFailed(_)));
}

// ============================================================================
// 2. HDR10 (PQ / BT.2020) -> SDR (BT.709) Tone Mapping (ACES & Reinhard)
// ============================================================================

#[test]
fn pq_eotf_oetf_roundtrip_monotonicity_and_bounds() {
    assert_eq!(pq_eotf_nits(0.0), 0.0);
    assert_eq!(pq_eotf_nits(-0.5), 0.0);
    assert_eq!(pq_eotf_nits(f32::NAN), 0.0);
    assert!((pq_eotf_nits(1.0) - PQ_PEAK_LUMINANCE_NITS).abs() < 1e-2);

    // Check strict monotonicity across [0.0, 1.0].
    let mut prev = -1.0f32;
    for i in 0..=200 {
        let pq = (i as f32) / 200.0;
        let nits = pq_eotf_nits(pq);
        assert!((0.0..=PQ_PEAK_LUMINANCE_NITS).contains(&nits));
        assert!(nits > prev, "PQ EOTF must be strictly monotonic at pq={pq}");
        prev = nits;
    }

    // Check roundtrip accuracy at key HDR luminance landmarks (nits).
    for &nits in &[0.0f32, 1.0, 18.0, 100.0, 203.0, 1000.0, 4000.0, 10000.0] {
        let pq = pq_oetf_from_nits(nits);
        let recovered = pq_eotf_nits(pq);
        let tol = (nits * 1e-3).max(1e-2);
        assert!(
            (recovered - nits).abs() <= tol,
            "PQ roundtrip mismatch at {nits} nits: got {recovered}"
        );
    }
}

#[test]
fn bt2020_to_bt709_matrix_preserves_d65_white_and_row_sums() {
    for (row_idx, row) in BT2020_TO_BT709_MATRIX.iter().enumerate() {
        let sum: f32 = row.iter().sum();
        assert!(
            (sum - 1.0).abs() < 1e-5,
            "BT.2020->BT.709 row {row_idx} sum must be 1.0, got {sum}"
        );
    }

    // Neutral gray / D65 white axis must remain neutral without tint shift.
    for &level in &[0.0f32, 0.25, 0.5, 1.0, 4.0] {
        let out = bt2020_to_bt709_linear([level, level, level]);
        for c in out {
            assert!(
                (c - level).abs() < 1e-4,
                "neutral gray {level} shifted to {out:?}"
            );
        }
    }
}

#[test]
fn aces_filmic_and_reinhard_monotonicity_black_white_clamping() {
    // Black & NaN & negative inputs clamp cleanly to 0.0.
    assert_eq!(tonemap_aces_filmic_scalar(0.0), 0.0);
    assert_eq!(tonemap_aces_filmic_scalar(-2.0), 0.0);
    assert_eq!(tonemap_aces_filmic_scalar(f32::NAN), 0.0);
    assert_eq!(tonemap_reinhard_scalar(0.0, 5.0), 0.0);
    assert_eq!(tonemap_reinhard_scalar(-2.0, 5.0), 0.0);
    assert_eq!(tonemap_reinhard_scalar(f32::NAN, 5.0), 0.0);

    // Extreme HDR highlights clamp cleanly to <= 1.0.
    assert_eq!(tonemap_aces_filmic_scalar(1000.0), 1.0);
    assert_eq!(tonemap_reinhard_scalar(5.0, 5.0), 1.0);
    assert_eq!(tonemap_reinhard_scalar(1000.0, 5.0), 1.0);

    // Dense monotonicity check for ACES Filmic and Extended Reinhard.
    let mut prev_aces = 0.0f32;
    let mut prev_reinhard = 0.0f32;
    for i in 1..=500 {
        let x = (i as f32) * 0.1;
        let a = tonemap_aces_filmic_scalar(x);
        let r = tonemap_reinhard_scalar(x, 5.0);
        assert!((0.0..=1.0).contains(&a));
        assert!((0.0..=1.0).contains(&r));
        assert!(a >= prev_aces, "ACES non-monotonic at x={x}: {a} < {prev_aces}");
        assert!(
            r >= prev_reinhard,
            "Reinhard non-monotonic at x={x}: {r} < {prev_reinhard}"
        );
        prev_aces = a;
        prev_reinhard = r;
    }

    // End-to-end HDR10 PQ -> BT.709 SDR curve monotonicity & bounds for both operators.
    for op in [ToneMapOperator::AcesFilmic, ToneMapOperator::Reinhard] {
        let cfg = HdrTonemapConfig::hdr10_to_sdr(op);
        assert_eq!(
            cfg.negotiate_decision(),
            HdrPipelineDecision::GpuToneMapToSdr { operator: op }
        );
        let black = tonemap_hdr10_pq_rgb_to_sdr_bt709([0.0, 0.0, 0.0], &cfg);
        assert_eq!(black, [0.0, 0.0, 0.0]);

        let mut prev_luma = 0.0f32;
        for step in 1..=100 {
            let pq = (step as f32) / 100.0;
            let sdr = tonemap_hdr10_pq_rgb_to_sdr_bt709([pq, pq, pq], &cfg);
            for ch in sdr {
                assert!((0.0..=1.0).contains(&ch), "channel out of [0,1]: {ch}");
            }
            assert!(
                sdr[0] >= prev_luma - 1e-6,
                "{op:?} end-to-end HDR->SDR non-monotonic at pq={pq}"
            );
            prev_luma = sdr[0];
        }
        assert!(prev_luma > 0.95, "{op:?} peak white should approach 1.0");
    }

    // Verify BT.709 OETF boundaries.
    assert_eq!(linear_to_bt709_oetf(0.0), 0.0);
    assert_eq!(linear_to_bt709_oetf(1.0), 1.0);
}

#[test]
fn hdr10_end_to_end_passthrough_bypasses_tonemapping_losslessly() {
    let passthrough = HdrTonemapConfig::hdr10_passthrough();
    assert_eq!(
        passthrough.negotiate_decision(),
        HdrPipelineDecision::PassthroughHdr10P010
    );
    let uniforms = passthrough.to_gpu_uniforms();
    assert_eq!(uniforms.is_hdr_pq, 1);
    assert_eq!(uniforms.tonemap_op, ToneMapOperator::Bypass as u32);
    assert_eq!(uniforms.sdr_target_peak_nits, DEFAULT_SDR_TARGET_PEAK_NITS);

    // Input PQ values pass through untouched (clamped to [0, 1]).
    let sample = [0.5081f32, 0.7518, 0.2500];
    let out = tonemap_hdr10_pq_rgb_to_sdr_bt709(sample, &passthrough);
    assert_eq!(out, sample);

    // SDR source bypasses HDR EOTF completely.
    let sdr_cfg = HdrTonemapConfig::sdr_passthrough(true);
    assert_eq!(
        sdr_cfg.negotiate_decision(),
        HdrPipelineDecision::PassthroughSdr
    );
    let sdr_u = sdr_cfg.to_gpu_uniforms();
    assert_eq!(sdr_u.is_hdr_pq, 0);
    assert_eq!(sdr_u.tonemap_op, 0);
}

// ============================================================================
// 3. TDR <= 300ms Self-Healing, Leak-Free Rebuild, Forced IDR & Storm Breaker
// ============================================================================

struct MockGpuPipeline {
    active_resources: u32,
    leaked_resources: u32,
    submissions_stopped: bool,
    forced_idr_armed: bool,
    fail_rebuild: bool,
    stages: Vec<RecoveryStage>,
    clock: Rc<Cell<u64>>,
    rebuild_cost_us: u64,
}

impl MockGpuPipeline {
    fn new(start_us: u64, rebuild_cost_us: u64) -> Self {
        Self {
            active_resources: 4, // e.g., device + shared pool + encoder + swapchain
            leaked_resources: 0,
            submissions_stopped: false,
            forced_idr_armed: false,
            fail_rebuild: false,
            stages: Vec::new(),
            clock: Rc::new(Cell::new(start_us)),
            rebuild_cost_us,
        }
    }

    fn now_us(&self) -> u64 {
        self.clock.get()
    }

    fn advance_us(&self, delta: u64) {
        self.clock.set(self.clock.get().saturating_add(delta));
    }
}

impl HotResetPipelineHooks for MockGpuPipeline {
    fn stop_old_frame_submission(&mut self) -> Result<(), MediaError> {
        self.stages.push(RecoveryStage::StopFrameSubmission);
        self.submissions_stopped = true;
        Ok(())
    }

    fn release_dirty_resources(&mut self) -> Result<(), MediaError> {
        self.stages.push(RecoveryStage::ReleaseDirtyResources);
        assert!(
            self.submissions_stopped,
            "old frame submissions must stop BEFORE releasing dirty GPU resources"
        );
        self.active_resources = 0;
        Ok(())
    }

    fn rebuild_device_and_session(&mut self, _trigger: RecoveryTrigger) -> Result<(), MediaError> {
        self.stages.push(RecoveryStage::RebuildDeviceAndSession);
        if self.active_resources != 0 {
            self.leaked_resources += self.active_resources;
        }
        self.advance_us(self.rebuild_cost_us);
        if self.fail_rebuild {
            return Err(MediaError::DeviceLost(HRESULT_DXGI_ERROR_DEVICE_RESET));
        }
        self.active_resources = 4;
        self.submissions_stopped = false;
        Ok(())
    }

    fn mark_force_first_frame_idr(&mut self) -> Result<(), MediaError> {
        self.stages.push(RecoveryStage::ForceFirstFrameIdr);
        self.forced_idr_armed = true;
        Ok(())
    }
}

#[test]
fn tdr_recovery_executes_four_phases_within_300ms_and_forces_idr() {
    let mut coord = TdrRecoveryCoordinator::new();
    let mut pipe = MockGpuPipeline::new(1_000_000, 45_000); // 45 ms rebuild << 300 ms SLA

    let err = MediaError::DeviceLost(HRESULT_DXGI_ERROR_DEVICE_REMOVED);
    assert!(TdrRecoveryCoordinator::is_device_removed_or_reset(&err));
    let trigger = TdrRecoveryCoordinator::classify_media_error(&err)
        .expect("DeviceLost must map to RecoveryTrigger");
    assert_eq!(
        trigger,
        RecoveryTrigger::DeviceRemoved {
            hr_code: HRESULT_DXGI_ERROR_DEVICE_REMOVED
        }
    );

    let clock_handle = Rc::clone(&pipe.clock);
    let report = coord
        .execute_recovery(trigger, || clock_handle.get(), &mut pipe)
        .expect("TDR recovery should succeed");

    assert_eq!(report.stages_executed, FULL_RECOVERY_STAGES);
    assert_eq!(pipe.stages, FULL_RECOVERY_STAGES);
    assert_eq!(pipe.leaked_resources, 0);
    assert_eq!(pipe.active_resources, 4);
    assert!(report.elapsed_us <= TDR_RECOVERY_BUDGET_US);
    assert!(report.within_300ms_budget);
    assert!(report.force_idr_required);
    assert!(report.intra_refresh_reset);
    assert_eq!(report.recovery_epoch, 1);
    assert!(pipe.forced_idr_armed);

    // First post-recovery frame consumes force_idr flag; subsequent frames do not.
    assert!(coord.consume_force_idr_flag());
    assert!(!coord.consume_force_idr_flag());
    assert_eq!(coord.stats().within_budget_recoveries, 1);
    assert_eq!(coord.stats().budget_violations, 0);
}

#[test]
fn tdr_failed_rebuild_releases_dirty_resources_zero_leak_and_trips_storm_breaker() {
    let mut coord = TdrRecoveryCoordinator::new();
    let mut pipe = MockGpuPipeline::new(10_000_000, 30_000);
    pipe.fail_rebuild = true;

    let clock_handle = Rc::clone(&pipe.clock);
    // Trigger TDR_STORM_MAX_EVENTS failures within the 10s storm window.
    for _ in 0..TDR_STORM_MAX_EVENTS {
        let res = coord.execute_recovery(
            RecoveryTrigger::DeviceReset {
                hr_code: HRESULT_DXGI_ERROR_DEVICE_RESET,
            },
            || clock_handle.get(),
            &mut pipe,
        );
        assert!(res.is_err());
        assert_eq!(pipe.active_resources, 0, "dirty resources must be released on failure");
        assert_eq!(pipe.leaked_resources, 0);
        pipe.advance_us(100_000);
    }

    // Next fault within storm window must trip circuit breaker without invoking rebuild.
    let stage_count_before = pipe.stages.len();
    let breaker_res = coord.execute_recovery(
        RecoveryTrigger::DeviceRemoved {
            hr_code: HRESULT_DXGI_ERROR_DEVICE_REMOVED,
        },
        || clock_handle.get(),
        &mut pipe,
    );
    assert!(breaker_res.is_err());
    assert_eq!(pipe.stages.len(), stage_count_before);
    assert_eq!(coord.stage(), RecoveryStage::CircuitBreakerOpen);
    assert!(coord.is_circuit_breaker_open(pipe.now_us()));
    assert_eq!(coord.stats().storm_breaker_trips, 1);

    // After cooldown elapses, half-open recovery succeeds cleanly.
    pipe.advance_us(TDR_CIRCUIT_COOLDOWN_US + 1);
    pipe.fail_rebuild = false;
    let recovered = coord
        .execute_recovery(
            RecoveryTrigger::DeviceReset {
                hr_code: HRESULT_DXGI_ERROR_DEVICE_RESET,
            },
            || clock_handle.get(),
            &mut pipe,
        )
        .expect("recovery should succeed after storm cooldown");
    assert!(recovered.within_300ms_budget);
    assert_eq!(pipe.leaked_resources, 0);
    assert_eq!(pipe.active_resources, 4);
}

#[test]
fn hot_reset_detects_resolution_hdr_and_yuv444_switches_without_leaks() {
    let base = default_low_latency_config(
        1920,
        1080,
        60,
        VideoCodecType::Hevc,
        PathProfile::Lan { fec_ratio_pct: 5 },
    );

    // 1. Resolution / refresh switch
    let mut res_4k = base.clone();
    res_4k.width = 3840;
    res_4k.height = 2160;
    res_4k.fps = 144;
    assert_eq!(
        TdrRecoveryCoordinator::detect_hot_reset_trigger(
            &base,
            &res_4k,
            false,
            false,
            ColorSpace::Bt709Full
        ),
        Some(RecoveryTrigger::ResolutionOrRefreshChanged {
            width: 3840,
            height: 2160,
            fps: 144,
        })
    );

    // 2. HDR10 toggle
    let mut hdr_cfg = base.clone();
    hdr_cfg.enable_10bit = true;
    hdr_cfg.pixel_format = PixelFormat::P010;
    assert_eq!(
        TdrRecoveryCoordinator::detect_hot_reset_trigger(
            &base,
            &hdr_cfg,
            false,
            true,
            ColorSpace::Bt2020PqHdr
        ),
        Some(RecoveryTrigger::HdrModeChanged {
            is_hdr: true,
            color_space: ColorSpace::Bt2020PqHdr,
        })
    );

    // 3. YUV444 <-> NV12 chroma switch
    let mut yuv444_cfg = base.clone();
    yuv444_cfg.pixel_format = PixelFormat::Yuv444;
    assert_eq!(
        TdrRecoveryCoordinator::detect_hot_reset_trigger(
            &base,
            &yuv444_cfg,
            false,
            false,
            ColorSpace::Bt709Full
        ),
        Some(RecoveryTrigger::ChromaFormatChanged {
            pixel_format: PixelFormat::Yuv444,
        })
    );

    // Planned rapid switches (> TDR_STORM_MAX_EVENTS) must succeed with 0 leaks and never trip fault breaker.
    let mut coord = TdrRecoveryCoordinator::new();
    let mut pipe = MockGpuPipeline::new(50_000_000, 20_000);
    let clock_handle = Rc::clone(&pipe.clock);
    for i in 0..8u32 {
        let trigger = if i % 2 == 0 {
            RecoveryTrigger::HdrModeChanged {
                is_hdr: true,
                color_space: ColorSpace::Bt2020PqHdr,
            }
        } else {
            RecoveryTrigger::ChromaFormatChanged {
                pixel_format: PixelFormat::Yuv444,
            }
        };
        let rep = coord
            .execute_recovery(trigger, || clock_handle.get(), &mut pipe)
            .expect("planned hot reset must never trip fault storm breaker");
        assert!(rep.within_300ms_budget);
        assert_eq!(pipe.leaked_resources, 0);
    }
    assert_eq!(coord.stats().storm_breaker_trips, 0);
    assert_eq!(coord.stats().total_recoveries, 8);
}

#[test]
fn tdr_budget_violation_and_decoder_session_invalidation_are_tracked() {
    let mut coord = TdrRecoveryCoordinator::new();
    // Simulate a slow 350 ms rebuild (> 300 ms SLA) for decoder session invalidation.
    let mut pipe = MockGpuPipeline::new(20_000_000, 350_000);
    let clock_handle = Rc::clone(&pipe.clock);

    let rep = coord
        .execute_recovery(
            RecoveryTrigger::DecoderSessionInvalidated { platform_code: -12903 },
            || clock_handle.get(),
            &mut pipe,
        )
        .expect("decoder session rebuild should still complete");
    assert_eq!(rep.elapsed_us, 350_000);
    assert!(!rep.within_300ms_budget);
    assert!(rep.force_idr_required);
    assert_eq!(coord.stats().budget_violations, 1);
    assert_eq!(coord.stats().within_budget_recoveries, 0);
    assert_eq!(pipe.leaked_resources, 0);
}

#[test]
fn tdr_phase_hook_error_resets_stage_to_idle() {
    struct FailingPhase1Hooks;
    impl HotResetPipelineHooks for FailingPhase1Hooks {
        fn stop_old_frame_submission(&mut self) -> Result<(), MediaError> {
            Err(MediaError::Platform {
                code: -1,
                msg: "quiesce failed".into(),
            })
        }
        fn release_dirty_resources(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
        fn rebuild_device_and_session(&mut self, _trigger: RecoveryTrigger) -> Result<(), MediaError> {
            Ok(())
        }
        fn mark_force_first_frame_idr(&mut self) -> Result<(), MediaError> {
            Ok(())
        }
    }

    let mut coord = TdrRecoveryCoordinator::new();
    let mut hooks = FailingPhase1Hooks;
    let res = coord.execute_recovery(
        RecoveryTrigger::DeviceReset {
            hr_code: HRESULT_DXGI_ERROR_DEVICE_RESET,
        },
        || 1_000_000,
        &mut hooks,
    );
    assert!(res.is_err());
    assert_eq!(coord.stage(), RecoveryStage::Idle);
}
