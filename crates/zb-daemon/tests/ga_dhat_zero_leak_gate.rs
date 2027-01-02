//! M4-T4 GA `dhat` Steady-State Zero-Leak & Standby Zero-Allocation Hard Gate:
//!
//! Uses `#[global_allocator] static ALLOC: dhat::Alloc = dhat::Alloc;` to prove:
//! 1. Across 1,000 consecutive full lifecycle rounds (after 1 warm-up round) exercising
//!    lazy 6.0 MiB `ArenaSlabPool` session alloc/reclaim, 0-RTT migration freeze, Session 0
//!    UAC transitions, privacy screen watchdog, and 16B binary IPC codec:
//!    - `delta_curr_bytes == 0` (zero net memory leak)
//!    - `delta_curr_blocks == 0` (zero live heap block leak)
//! 2. Across 1,000 consecutive standby hot-path rounds (45s signaling heartbeat + 16B IPC
//!    header parse + Session 0 state machine + 600ms migration freeze buffer):
//!    - `delta_total_blocks == 0` and `delta_total_bytes == 0` (strictly 0 dynamic heap allocations).

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use zb_daemon::{
    DaemonIpcServer, DaemonRole, HostDesktopBridge, LocalIpcServer, ObservedDesktop,
    PRIVACY_HEARTBEAT_TIMEOUT_MS, PrivacyRestoreReason, PrivacyScreenWatchdog,
    PrivacyWatchdogConfig, SESSION_RECLAIM_DELAY_MS, Session0DesktopSupervisor,
    StandbyDaemonController, build_ipc_frame, decode_ping_payload, decode_status_snapshot,
    decode_svc_control_frame, encode_ping_payload,
};
use zb_input::{
    FreezeTickOutcome, HidKeyCode, InputError, InputEvent, InputInjector, InputWatchdog,
    InputWatchdogPolicy, MigrationInputFreezeBuffer,
};
use zb_net::{
    CongestionController, CongestionSample, GccLiteConfig, GccLiteController, MicrosecondPacer,
    NetworkPathEvent, STANDBY_HEARTBEAT_FRAME_BYTES, StandbyHeartbeatFrame,
};
use zb_proto::{
    ArenaSlabPool, ChannelId, DeviceCode9, DeviceId, IpcMsgType, NetPathType,
    PRIVACY_CTRL_FRAME_BYTES, PathProfile, PathState, PrivacyCtrlFrame, PrivacyMode,
    PrivacyScreensaverStyle, SIGNAL_HEARTBEAT_INTERVAL_SEC, WIN_SVC_PIPE_NAME, ZbIpcHeader,
    parse_ipc_frame,
};

const STEADY_STATE_ROUNDS: u64 = 1_000;
const HOT_PATH_ROUNDS: u64 = 1_000;

struct ZeroAllocCountingInjector {
    injected: AtomicUsize,
    releases: AtomicUsize,
}

impl ZeroAllocCountingInjector {
    const fn new() -> Self {
        Self {
            injected: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
        }
    }
}

impl InputInjector for ZeroAllocCountingInjector {
    fn inject(&self, _event: InputEvent) -> Result<(), InputError> {
        self.injected.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn ensure_virtual_gamepad(&mut self, _slot_index: u8) -> Result<(), InputError> {
        Ok(())
    }

    fn remove_virtual_gamepad(&mut self, _slot_index: u8) -> Result<(), InputError> {
        Ok(())
    }

    fn release_all_keys(&self) {
        self.releases.fetch_add(1, Ordering::Relaxed);
    }
}

fn run_one_full_lifecycle_round(
    round: u64,
    controller: &StandbyDaemonController,
    ipc: &LocalIpcServer,
    bridge: &HostDesktopBridge,
    watchdog: &PrivacyScreenWatchdog,
    supervisor: &mut Session0DesktopSupervisor,
    injector: &ZeroAllocCountingInjector,
) {
    let base_ms = (round + 1) * 20_000;
    let sid = (round as u32) + 1;

    // 1. Lazy 6.0 MiB ArenaSlabPool allocation on session start
    let alloc_bytes = controller.on_session_start(sid, base_ms);
    assert_eq!(alloc_bytes, ArenaSlabPool::TOTAL_BYTES);

    // 2. 0-RTT migration (< 50 ms fast flush + >= 600 ms timeout release)
    controller
        .submit_session_input(
            InputEvent::Key {
                hid: HidKeyCode(0x1A),
                pressed: true,
                modifiers: 0,
            },
            base_ms + 10,
            injector,
        )
        .expect("submit key");
    controller.on_migration_start(sid, PathState::PathMigrating, base_ms + 20);
    controller
        .submit_session_input(
            InputEvent::MouseMoveRel { dx: 4, dy: -2 },
            base_ms + 30,
            injector,
        )
        .expect("buffer rel");
    let path_evt = NetworkPathEvent {
        session_id: sid,
        old_path: NetPathType::WanStunConeP2p,
        new_path: NetPathType::WanIpv6Direct,
        active_profile: PathProfile::default(),
        peer_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 47990),
        rtt_us: 8_000,
        is_zero_rtt_migration: true,
    };
    let flush = controller
        .on_network_path_event(&path_evt, base_ms + 45, injector)
        .expect("0-RTT flush")
        .expect("summary present");
    assert!(!flush.timed_out);

    // 600ms timeout anti-stuck-key guard
    controller.on_migration_start(sid, PathState::RelayToP2pUpgrade, base_ms + 100);
    let timeout_out = controller.tick_migration_input(base_ms + 700, injector);
    assert!(matches!(
        timeout_out,
        FreezeTickOutcome::TimeoutReleased { .. }
    ));

    // 3. Session 0 UAC transition + unconditional privacy revocation + return to Default
    watchdog.activate(base_ms + 1_000);
    let uac_us = (base_ms + 1_050) * 1_000;
    let uac_plan = supervisor
        .on_desktop_switch(ObservedDesktop::Uac, uac_us, Some(bridge), Some(watchdog))
        .expect("UAC plan");
    assert!(uac_plan.privacy_revoked);
    assert!(!watchdog.is_privacy_active());
    let (shdr, spl, _) = parse_ipc_frame(uac_plan.ipc_frame_bytes()).expect("parse svc frame");
    let _ack = ipc.handle_frame(&shdr, spl).expect("handle SecureDesktopEvt");
    let done1 = supervisor.complete_recovery(uac_us + 35_000, Some(bridge));
    assert!(done1.within_sla);

    let back_plan = supervisor
        .on_desktop_switch(
            ObservedDesktop::Default,
            uac_us + 100_000,
            Some(bridge),
            Some(watchdog),
        )
        .expect("Default plan");
    let (bhdr, bpl, _) = parse_ipc_frame(back_plan.ipc_frame_bytes()).expect("parse back frame");
    let _back_ack = ipc.handle_frame(&bhdr, bpl).expect("handle Default ACK");
    let done2 = supervisor.complete_recovery(uac_us + 130_000, Some(bridge));
    assert!(done2.within_sla);

    // 4. Privacy watchdog 5s heartbeat timeout restore
    watchdog.activate(base_ms + 2_000);
    assert_eq!(
        watchdog.tick(base_ms + 2_000 + PRIVACY_HEARTBEAT_TIMEOUT_MS),
        Some(PrivacyRestoreReason::HeartbeatTimeout)
    );
    assert!(!watchdog.is_privacy_active());

    // 5. 16B binary IPC Ping & GetStatusReq encode/dispatch/decode
    let ping_req = build_ipc_frame(
        IpcMsgType::Ping,
        sid,
        0,
        &encode_ping_payload(base_ms),
    )
    .expect("build ping");
    let (phdr, ppl, _) = parse_ipc_frame(&ping_req).expect("parse ping");
    let ping_resp = ipc.handle_frame(&phdr, ppl).expect("handle ping");
    let (_, prpl, _) = parse_ipc_frame(&ping_resp).expect("parse ping resp");
    assert_eq!(decode_ping_payload(prpl).expect("decode ping"), base_ms);

    let status_req = build_ipc_frame(IpcMsgType::GetStatusReq, sid + 1, 0, &[]).expect("build status");
    let (st_hdr, st_pl, _) = parse_ipc_frame(&status_req).expect("parse status");
    let status_resp = ipc.handle_frame(&st_hdr, st_pl).expect("handle status");
    let (_, st_rpl, _) = parse_ipc_frame(&status_resp).expect("parse status resp");
    let snap = decode_status_snapshot(st_rpl).expect("decode status snapshot");
    assert_eq!(snap.active_sessions, 1);

    // 6. Session end + 5s idle ArenaSlabPool OS reclamation
    assert_eq!(controller.on_session_end(sid, base_ms + 8_000), 0);
    assert!(controller.reclaim_if_idle(base_ms + 8_000 + SESSION_RECLAIM_DELAY_MS));
    assert!(!controller.has_allocated_session_pool());
    assert_eq!(controller.allocated_pool_bytes(), 0);
}

#[test]
fn ga_dhat_steady_state_zero_leak_and_standby_zero_alloc_gate() {
    let _profiler = dhat::Profiler::builder().testing().build();

    let bridge = Arc::new(HostDesktopBridge::new());
    let watchdog = Arc::new(PrivacyScreenWatchdog::new(PrivacyWatchdogConfig::default()));
    let ipc = Arc::new(LocalIpcServer::new(
        DaemonRole::SystemService,
        WIN_SVC_PIPE_NAME,
        DeviceId([0xD4; 16]),
        Some(DeviceCode9(444_555_666)),
        "040404",
        Arc::clone(&bridge),
    ));
    let controller = StandbyDaemonController::with_options(
        DaemonRole::SystemService,
        Arc::clone(&ipc),
        "wss://signal.zerobound.invalid/v1",
        Arc::clone(&bridge),
        Arc::clone(&watchdog),
        0,
        SESSION_RECLAIM_DELAY_MS,
    );
    let mut supervisor = Session0DesktopSupervisor::new(1);
    let injector = ZeroAllocCountingInjector::new();

    // ========================================================================
    // Phase 1: Warm up 1 full round, then run 1,000 steady-state full rounds
    // ========================================================================
    run_one_full_lifecycle_round(
        0,
        &controller,
        &ipc,
        &bridge,
        &watchdog,
        &mut supervisor,
        &injector,
    );

    let steady_before = dhat::HeapStats::get();

    for round in 1..=STEADY_STATE_ROUNDS {
        run_one_full_lifecycle_round(
            round,
            &controller,
            &ipc,
            &bridge,
            &watchdog,
            &mut supervisor,
            &injector,
        );
    }

    let steady_after = dhat::HeapStats::get();
    let delta_curr_bytes = steady_after.curr_bytes as isize - steady_before.curr_bytes as isize;
    let delta_curr_blocks = steady_after.curr_blocks as isize - steady_before.curr_blocks as isize;

    assert_eq!(
        delta_curr_bytes, 0,
        "steady-state 1,000-round GA gate leaked bytes: delta_curr_bytes={delta_curr_bytes}"
    );
    assert_eq!(
        delta_curr_blocks, 0,
        "steady-state 1,000-round GA gate leaked heap blocks: delta_curr_blocks={delta_curr_blocks}"
    );
    assert_eq!(controller.active_sessions(), 0);
    assert_eq!(controller.allocated_pool_bytes(), 0);
    assert_eq!(controller.pool_lifecycle_counts(), (STEADY_STATE_ROUNDS + 1, STEADY_STATE_ROUNDS + 1));

    // ========================================================================
    // Phase 2: Standby Hot Path (45s Heartbeat + 16B IPC Header Parse +
    //          Session 0 State Machine + 600ms Freeze Buffer) — STRICTLY 0 ALLOC
    // ========================================================================
    let mut ping_wire = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
    let mut pong_wire = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
    let mut privacy_wire = [0u8; PRIVACY_CTRL_FRAME_BYTES];
    let mut hr_pacer = MicrosecondPacer::for_high_refresh(120_000_000);
    let mut hr_gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 110_000_000,
        base_fps_cap: 240,
        ..GccLiteConfig::default()
    });
    let mut input_wd = InputWatchdog::new(InputWatchdogPolicy::default(), 0);
    let mut freeze = MigrationInputFreezeBuffer::new();

    // Pre-build a stack-allocated 24B (16B ZbIpcHeader + 8B ping payload) frame for zero-alloc parse.
    let mut stack_ipc_frame = [0u8; 24];
    let hdr = ZbIpcHeader::new(IpcMsgType::Ping, 1, 8, 0);
    stack_ipc_frame[0..2].copy_from_slice(&hdr.magic.to_le_bytes());
    stack_ipc_frame[2] = hdr.version;
    stack_ipc_frame[3] = hdr.flags;
    stack_ipc_frame[4..6].copy_from_slice(&hdr.msg_type.to_le_bytes());
    stack_ipc_frame[6..8].copy_from_slice(&hdr.reserved.to_le_bytes());
    stack_ipc_frame[8..12].copy_from_slice(&hdr.seq_id.to_le_bytes());
    stack_ipc_frame[12..16].copy_from_slice(&hdr.payload_len.to_le_bytes());
    stack_ipc_frame[16..24].copy_from_slice(&42u64.to_le_bytes());

    let hot_before = dhat::HeapStats::get();

    for iter in 0u64..HOT_PATH_ROUNDS {
        let now_ms = (iter + 1) * SIGNAL_HEARTBEAT_INTERVAL_SEC * 1_000;

        // 1. 45s zero-alloc standby signaling heartbeat
        let ping = controller
            .standby_heartbeat_tick_zero_alloc(now_ms, &mut ping_wire)
            .expect("zero-alloc standby ping");
        let pong = StandbyHeartbeatFrame::new_pong(ping.seq, now_ms + 6);
        pong.encode_into(&mut pong_wire);
        let decoded_pong = controller
            .process_standby_pong_zero_alloc(&pong_wire)
            .expect("decode standby pong")
            .expect("pong present");
        assert_eq!(decoded_pong.seq, ping.seq);

        // 2. 16B ZbIpcHeader zero-alloc parse
        let (parsed_hdr, parsed_pl, remainder) =
            parse_ipc_frame(&stack_ipc_frame).expect("zero-alloc 16B IPC parse");
        assert_eq!(parsed_hdr.msg_type, IpcMsgType::Ping as u16);
        assert_eq!(parsed_pl.len(), 8);
        assert!(remainder.is_empty());

        // 3. Session 0 desktop state machine + 40B binary control frame decode
        let uac_us = now_ms * 1_000;
        let plan = supervisor
            .on_desktop_switch(ObservedDesktop::Uac, uac_us, None, None)
            .expect("zero-alloc UAC switch");
        let (_svc_hdr, _svc_pl) =
            decode_svc_control_frame(plan.ipc_frame_bytes()).expect("zero-alloc 40B decode");
        let _ = supervisor.complete_recovery(uac_us + 20_000, None);
        let _ = supervisor
            .on_desktop_switch(ObservedDesktop::Default, uac_us + 50_000, None, None)
            .expect("zero-alloc Default switch");
        let _ = supervisor.complete_recovery(uac_us + 70_000, None);

        // 4. 600ms MigrationInputFreezeBuffer hot path (flush + timeout release)
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x1A),
                    pressed: true,
                    modifiers: 0,
                },
                now_ms,
                &mut input_wd,
                &injector,
            )
            .expect("zero-alloc submit");
        freeze.begin_freeze_with_watchdog(&mut input_wd, PathState::PathMigrating, now_ms + 5);
        freeze
            .submit(
                InputEvent::MouseMoveRel { dx: 3, dy: -1 },
                now_ms + 15,
                &mut input_wd,
                &injector,
            )
            .expect("zero-alloc buffer");
        let _ = freeze
            .on_migration_complete(now_ms + 30, &mut input_wd, &injector)
            .expect("zero-alloc flush");
        freeze.begin_freeze_with_watchdog(&mut input_wd, PathState::PathMigrating, now_ms + 50);
        let _ = freeze.tick(now_ms + 650, &mut input_wd, &injector);

        // 5. V014-B4: PrivacyCtrlFrame + High-Refresh MicrosecondPacer + GccLiteController (0 alloc)
        let pcmd = PrivacyCtrlFrame::command(
            PrivacyMode::Screensaver,
            PrivacyScreensaverStyle::CustomImage,
            true,
            (iter as u16).wrapping_add(1),
        );
        let n = pcmd.encode(&mut privacy_wire).expect("zero-alloc privacy encode");
        assert_eq!(n, PRIVACY_CTRL_FRAME_BYTES);
        let pdec = PrivacyCtrlFrame::decode(&privacy_wire).expect("zero-alloc privacy decode");
        assert_eq!(pdec.mode, PrivacyMode::Screensaver);

        hr_pacer.begin_frame(4_166, 96);
        let _ = hr_pacer.schedule_packet(ChannelId::VideoStream, 1300, iter * 4_166);
        let _ = hr_pacer.schedule_packet(ChannelId::RealtimeInput, 48, iter * 4_166);
        hr_pacer.end_frame();
        let sample = CongestionSample {
            now_ms: (iter + 1) * 50,
            owd_us: Some(1_200),
            owd_gradient_us: 10,
            rtt_us: 2_400,
            rx_bitrate_bps: 105_000_000,
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            decode_p95_us: 1_500,
            frame_interval_us: 4_166,
            data_shards: 16,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        let _ = hr_gcc.on_telemetry(&sample);
    }

    let hot_after = dhat::HeapStats::get();
    let hot_delta_total_blocks = hot_after.total_blocks - hot_before.total_blocks;
    let hot_delta_total_bytes = hot_after.total_bytes - hot_before.total_bytes;

    assert_eq!(
        hot_delta_total_blocks, 0,
        "standby hot path must incur EXACTLY 0 dynamic heap allocations across {HOT_PATH_ROUNDS} rounds"
    );
    assert_eq!(
        hot_delta_total_bytes, 0,
        "standby hot path must allocate EXACTLY 0 heap bytes across {HOT_PATH_ROUNDS} rounds"
    );
}
