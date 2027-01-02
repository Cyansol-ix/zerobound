//! M3-T5 System Integration Test Suite:
//! 1. `Session0DesktopSupervisor`: `Default -> Winlogon (UAC) -> Default` recovery within
//!    `<= 150 ms`, mandatory immediate privacy screen revocation (`<= 500 ms`), WTS session
//!    events, SAS (`Ctrl+Alt+Del`) elevation action, and 16B `ZbIpcHeader` `zb-service <-> zb-agent`
//!    binary control frame roundtrip against `LocalIpcServer`.
//! 2. `MigrationInputFreezeBuffer` + `StandbyDaemonController`: `< 600 ms` (`40 ms`) 0-RTT
//!    migration FIFO key flush, relative mouse delta coalescing, stale absolute cursor
//!    deduplication, `300 ms` active timeout suspension during migration, and `>= 600 ms` timeout
//!    discard + forced `release_all_keys()`.
//! 3. `send_wol_magic_burst` + `WolTargetRegistry`: real loopback UDP socket receiving exactly
//!    3 × 102-byte standard AMD Magic Packets, plus strict rejection of all-zero, broadcast, and
//!    multicast MAC addresses.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zb_daemon::{
    DaemonIpcServer, DaemonRole, DesktopKind, HostDesktopBridge, LocalIpcServer, ObservedDesktop,
    PRIVACY_FORCE_RESTORE_MAX_MS, PrivacyRestoreReason, PrivacyScreenWatchdog,
    PrivacyWatchdogConfig, RecoveryAction, SESSION_RECLAIM_DELAY_MS, SESSION0_RECOVERY_SLA_US,
    SVC_CTRL_FLAG_REBUILD_CAPTURE, SVC_CTRL_FLAG_REBUILD_INPUT, SVC_CTRL_FLAG_RESTORE,
    SVC_CTRL_FLAG_REVOKE_PRIVACY, SVC_CTRL_FLAG_SEND_SAS, SVC_DESKTOP_CTRL_FRAME_BYTES,
    Session0DesktopSupervisor, StandbyDaemonController, WOL_BURST_COUNT, WOL_MAGIC_PACKET_BYTES,
    WolError, WtsSessionEvent, build_wol_magic_packet, decode_svc_control_frame, parse_mac_address,
    send_wol_magic_burst,
};
use zb_input::{
    FreezeSubmitOutcome, FreezeTickOutcome, HidKeyCode, InputError, InputEvent, InputInjector,
};
use zb_net::NetworkPathEvent;
use zb_proto::{
    DeviceCode9, DeviceId, IpcMsgType, NetPathType, PathProfile, PathState, WIN_SVC_PIPE_NAME,
    parse_ipc_frame,
};

struct RecordingInjector {
    events: Mutex<Vec<InputEvent>>,
    release_all_calls: AtomicUsize,
}

impl RecordingInjector {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            release_all_calls: AtomicUsize::new(0),
        }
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

    fn remove_virtual_gamepad(&mut self, _slot_index: u8) -> Result<(), InputError> {
        Ok(())
    }

    fn release_all_keys(&self) {
        self.release_all_calls.fetch_add(1, Ordering::Relaxed);
    }
}

fn build_test_controller(bridge: Arc<HostDesktopBridge>, wd: Arc<PrivacyScreenWatchdog>) -> StandbyDaemonController {
    let ipc = Arc::new(LocalIpcServer::new(
        DaemonRole::SystemService,
        WIN_SVC_PIPE_NAME,
        DeviceId([0x35; 16]),
        Some(DeviceCode9(350_000_001)),
        "654321",
        Arc::clone(&bridge),
    ));
    StandbyDaemonController::with_options(
        DaemonRole::SystemService,
        ipc,
        "wss://signal.zerobound.invalid/v1",
        bridge,
        wd,
        0,
        SESSION_RECLAIM_DELAY_MS,
    )
}

// ============================================================================
// Test 1: Windows Session 0 UAC Penetration, <=150ms Recovery, Privacy Revoke & 16B IPC
// ============================================================================

#[test]
fn session0_uac_default_winlogon_default_recovers_within_150ms_and_revokes_privacy() {
    let bridge = Arc::new(HostDesktopBridge::new());
    let privacy_restored = Arc::new(AtomicBool::new(false));
    let privacy_restored_cb = Arc::clone(&privacy_restored);
    let watchdog = Arc::new(PrivacyScreenWatchdog::with_restore_callback(
        PrivacyWatchdogConfig::default(),
        move |_reason| {
            privacy_restored_cb.store(true, Ordering::Release);
        },
    ));
    let ipc_server = LocalIpcServer::new(
        DaemonRole::SystemService,
        WIN_SVC_PIPE_NAME,
        DeviceId([0x50; 16]),
        Some(DeviceCode9(501_202_303)),
        "889900",
        Arc::clone(&bridge),
    );

    let mut supervisor = Session0DesktopSupervisor::new(1);
    assert_eq!(supervisor.svc_pipe_name(), WIN_SVC_PIPE_NAME);
    supervisor.set_net_path(NetPathType::WanStunConeP2p);

    // Enable privacy screen while on DefaultUser desktop.
    watchdog.activate(10_000);
    assert!(watchdog.is_privacy_active());

    // 1. Default -> UAC Secure Desktop (Winlogon)
    let uac_plan = supervisor
        .on_desktop_switch(
            ObservedDesktop::Uac,
            10_000_000,
            Some(&bridge),
            Some(&watchdog),
        )
        .expect("Default -> UAC plan");

    // Privacy screen MUST be revoked immediately (<= 500ms ceiling).
    assert!(uac_plan.privacy_revoked);
    assert!(!watchdog.is_privacy_active());
    assert!(privacy_restored.load(Ordering::Acquire));
    assert!(watchdog.last_restore_latency_us() <= PRIVACY_FORCE_RESTORE_MAX_MS * 1_000);
    assert_eq!(
        watchdog.last_restore_reason(),
        Some(PrivacyRestoreReason::SecureDesktopSwitch)
    );

    // Bounded recovery plan includes desktop rebind, capture/input rebuild, and 16B IPC notify.
    assert!(uac_plan.actions().any(|a| matches!(
        a,
        RecoveryAction::RebindInputDesktop {
            target: DesktopKind::UacSecure,
            session_id: 1
        }
    )));
    assert!(uac_plan.actions().any(|a| matches!(
        a,
        RecoveryAction::RebuildCapturePipeline {
            target: DesktopKind::UacSecure,
            session_id: 1
        }
    )));
    assert!(uac_plan.actions().any(|a| matches!(
        a,
        RecoveryAction::RebuildInputChannel {
            target: DesktopKind::UacSecure,
            session_id: 1
        }
    )));

    // Validate 16B ZbIpcHeader + 24B binary control frame and dispatch through LocalIpcServer.
    let frame_bytes = uac_plan.ipc_frame_bytes();
    assert_eq!(frame_bytes.len(), SVC_DESKTOP_CTRL_FRAME_BYTES);
    let (hdr, payload) = decode_svc_control_frame(frame_bytes).expect("decode svc control frame");
    assert_eq!(hdr.msg_type, IpcMsgType::SecureDesktopEvt as u16);
    assert_eq!(payload.desktop_kind, DesktopKind::UacSecure);
    assert_eq!(payload.net_path_tier, NetPathType::WanStunConeP2p);
    assert!(payload.privacy_force_off);
    assert_ne!(payload.flags & SVC_CTRL_FLAG_REVOKE_PRIVACY, 0);
    assert_ne!(payload.flags & SVC_CTRL_FLAG_REBUILD_CAPTURE, 0);
    assert_ne!(payload.flags & SVC_CTRL_FLAG_REBUILD_INPUT, 0);

    let (parsed_hdr, raw_pl, _) = parse_ipc_frame(frame_bytes).expect("parse 16B IPC frame");
    let ack_frame = ipc_server
        .handle_frame(&parsed_hdr, raw_pl)
        .expect("LocalIpcServer handles Session0 binary SecureDesktopEvt");
    let (ack_hdr, ack_pl, _) = parse_ipc_frame(&ack_frame).expect("parse IPC ACK");
    assert_eq!(ack_hdr.msg_type, IpcMsgType::SecureDesktopEvt as u16);
    assert_eq!(ack_pl[0], DesktopKind::UacSecure as u8);

    // Complete recovery in 58 ms (well within <= 150 ms SLA).
    let uac_done = supervisor.complete_recovery(10_058_000, Some(&bridge));
    assert!(uac_done.within_sla);
    assert_eq!(uac_done.elapsed_us, 58_000);
    assert!(uac_done.elapsed_us <= SESSION0_RECOVERY_SLA_US);

    // 2. UAC -> DefaultUser return in 44 ms (<= 150 ms SLA).
    let back_plan = supervisor
        .on_desktop_switch(
            ObservedDesktop::Default,
            11_000_000,
            Some(&bridge),
            Some(&watchdog),
        )
        .expect("UAC -> Default plan");
    let (_, back_payload) = decode_svc_control_frame(back_plan.ipc_frame_bytes()).unwrap();
    assert_eq!(back_payload.desktop_kind, DesktopKind::DefaultUser);
    assert_ne!(back_payload.flags & SVC_CTRL_FLAG_RESTORE, 0);

    let (back_hdr, back_raw, _) = parse_ipc_frame(back_plan.ipc_frame_bytes()).unwrap();
    let back_ack = ipc_server.handle_frame(&back_hdr, back_raw).unwrap();
    let (_, back_ack_pl, _) = parse_ipc_frame(&back_ack).unwrap();
    assert_eq!(back_ack_pl[0], DesktopKind::DefaultUser as u8);

    let back_done = supervisor.complete_recovery(11_044_000, Some(&bridge));
    assert!(back_done.within_sla);
    assert_eq!(back_done.elapsed_us, 44_000);
    assert_eq!(supervisor.sla_violations(), 0);
    assert_eq!(supervisor.recoveries_completed(), 2);

    // 3. WTS Lock / Unlock / ConsoleConnect / SAS (Ctrl+Alt+Del) + Screensaver privacy revoke
    watchdog.activate(20_000);
    let lock_plan = supervisor
        .on_wts_event(
            WtsSessionEvent::SessionLock,
            1,
            20_000_000,
            Some(&bridge),
            Some(&watchdog),
        )
        .unwrap();
    assert!(lock_plan.privacy_revoked);
    assert!(!watchdog.is_privacy_active());
    assert_eq!(supervisor.current_desktop(), ObservedDesktop::Winlogon);
    let _ = supervisor.complete_recovery(20_035_000, Some(&bridge));

    let unlock_plan = supervisor
        .on_wts_event(
            WtsSessionEvent::SessionUnlock,
            2,
            21_000_000,
            Some(&bridge),
            Some(&watchdog),
        )
        .unwrap();
    assert_eq!(unlock_plan.console_session_id, 2);
    assert_eq!(supervisor.active_console_session_id(), 2);
    let _ = supervisor.complete_recovery(21_025_000, Some(&bridge));

    watchdog.activate(22_000);
    let sas_plan = supervisor
        .on_sas_request(22_000_000, Some(&bridge), Some(&watchdog))
        .unwrap();
    assert!(sas_plan.privacy_revoked);
    assert!(!watchdog.is_privacy_active());
    assert!(sas_plan
        .actions()
        .any(|a| matches!(a, RecoveryAction::InvokeSendSas { session_id: 2 })));
    let (_, sas_payload) = decode_svc_control_frame(sas_plan.ipc_frame_bytes()).unwrap();
    assert_ne!(sas_payload.flags & SVC_CTRL_FLAG_SEND_SAS, 0);
    assert_eq!(supervisor.sas_requests(), 1);
}

// ============================================================================
// Test 2: 0-RTT Migration 600ms Input Freeze Buffer (<600ms Flush & >=600ms Release)
// ============================================================================

#[test]
fn migration_freeze_buffer_flushes_at_40ms_and_releases_all_keys_after_600ms() {
    let bridge = Arc::new(HostDesktopBridge::new());
    let wd = Arc::new(PrivacyScreenWatchdog::default());
    let controller = build_test_controller(bridge, wd);
    let injector = RecordingInjector::new();

    // Hold 'W' (0x1A) before 0-RTT migration starts at t=1000ms.
    let res = controller
        .submit_session_input(
            InputEvent::Key {
                hid: HidKeyCode(0x1A),
                pressed: true,
                modifiers: 0,
            },
            1_000,
            &injector,
        )
        .unwrap();
    assert_eq!(res, FreezeSubmitOutcome::InjectedImmediately);

    // Enter 0-RTT migration freeze window at t=1010ms.
    controller.on_migration_start(77, PathState::PathMigrating, 1_010);
    assert!(controller.is_input_migration_frozen());

    // During 40ms Wi-Fi <-> 5G migration, submit discrete keys, relative deltas, and 3 abs positions.
    assert_eq!(
        controller
            .submit_session_input(
                InputEvent::Key {
                    hid: HidKeyCode(0x04), // 'A'
                    pressed: true,
                    modifiers: 0,
                },
                1_020,
                &injector,
            )
            .unwrap(),
        FreezeSubmitOutcome::Buffered
    );
    assert_eq!(
        controller
            .submit_session_input(
                InputEvent::Key {
                    hid: HidKeyCode(0x2C), // Space
                    pressed: true,
                    modifiers: 0,
                },
                1_025,
                &injector,
            )
            .unwrap(),
        FreezeSubmitOutcome::Buffered
    );
    assert_eq!(
        controller
            .submit_session_input(InputEvent::MouseMoveRel { dx: 15, dy: -8 }, 1_030, &injector)
            .unwrap(),
        FreezeSubmitOutcome::Buffered
    );
    assert_eq!(
        controller
            .submit_session_input(InputEvent::MouseMoveRel { dx: -5, dy: 18 }, 1_035, &injector)
            .unwrap(),
        FreezeSubmitOutcome::Buffered
    );
    assert_eq!(
        controller
            .submit_session_input(
                InputEvent::MouseMoveAbs {
                    norm_x: 111_000,
                    norm_y: 222_000,
                },
                1_036,
                &injector,
            )
            .unwrap(),
        FreezeSubmitOutcome::Buffered
    );
    assert_eq!(
        controller
            .submit_session_input(
                InputEvent::MouseMoveAbs {
                    norm_x: 333_000,
                    norm_y: 444_000,
                },
                1_038,
                &injector,
            )
            .unwrap(),
        FreezeSubmitOutcome::Buffered
    );
    assert_eq!(
        controller
            .submit_session_input(
                InputEvent::MouseMoveAbs {
                    norm_x: 900_000,
                    norm_y: 800_000,
                },
                1_040,
                &injector,
            )
            .unwrap(),
        FreezeSubmitOutcome::Buffered
    );

    // While frozen, no new events should have hit the injector yet.
    assert_eq!(injector.events.lock().unwrap().len(), 1);

    // Ignore unrelated session_id NetworkPathEvent while session 77 is frozen!
    let wrong_session_evt = NetworkPathEvent {
        session_id: 999,
        old_path: NetPathType::WanStunConeP2p,
        new_path: NetPathType::WanIpv6Direct,
        active_profile: PathProfile::default(),
        peer_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 47990),
        rtt_us: 10_000,
        is_zero_rtt_migration: true,
    };
    assert!(
        controller
            .on_network_path_event(&wrong_session_evt, 1_045, &injector)
            .unwrap()
            .is_none()
    );
    assert!(controller.is_input_migration_frozen());

    // 0-RTT migration completes at t=1050ms (40ms elapsed < 600ms) via NetworkPathEvent.
    let path_evt = NetworkPathEvent {
        session_id: 77,
        old_path: NetPathType::WanStunConeP2p,
        new_path: NetPathType::WanIpv6Direct,
        active_profile: PathProfile::default(),
        peer_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 47990),
        rtt_us: 12_000,
        is_zero_rtt_migration: true,
    };
    let summary = controller
        .on_network_path_event(&path_evt, 1_050, &injector)
        .unwrap()
        .expect("0-RTT path event flushes freeze buffer");
    assert!(!summary.timed_out);
    assert_eq!(summary.flushed_discrete, 2);
    assert_eq!(summary.coalesced_rel_dx, 10);
    assert_eq!(summary.coalesced_rel_dy, 10);
    assert_eq!(summary.flushed_rel_events, 1);
    assert!(summary.flushed_abs);
    assert_eq!(summary.dropped_stale_abs, 2);
    assert!(!controller.is_input_migration_frozen());

    {
        let evs = injector.events.lock().unwrap();
        assert_eq!(evs.len(), 5);
        assert_eq!(
            evs[1],
            InputEvent::Key {
                hid: HidKeyCode(0x04),
                pressed: true,
                modifiers: 0,
            }
        );
        assert_eq!(
            evs[2],
            InputEvent::Key {
                hid: HidKeyCode(0x2C),
                pressed: true,
                modifiers: 0,
            }
        );
        assert_eq!(evs[3], InputEvent::MouseMoveRel { dx: 10, dy: 10 });
        assert_eq!(
            evs[4],
            InputEvent::MouseMoveAbs {
                norm_x: 900_000,
                norm_y: 800_000,
            }
        );
    }

    // Now test >= 600ms failed migration: pauses 300ms active watchdog, then releases all at 600ms.
    controller.on_migration_start(77, PathState::RelayToP2pUpgrade, 2_000);
    controller
        .submit_session_input(
            InputEvent::Key {
                hid: HidKeyCode(0x07), // 'D' buffered during failed migration
                pressed: true,
                modifiers: 0,
            },
            2_100,
            &injector,
        )
        .unwrap();

    // At +400ms (> 300ms normal timeout, < 600ms migration limit): MUST still hold!
    assert_eq!(
        controller.tick_migration_input(2_400, &injector),
        FreezeTickOutcome::Holding {
            elapsed_ms: 400,
            buffered_discrete: 1,
        }
    );
    assert_eq!(injector.release_all_calls.load(Ordering::Relaxed), 0);

    // At +600ms (t=2600ms): MUST discard buffered 'D' and force release_all_keys() for W/A/Space!
    let timeout_out = controller.tick_migration_input(2_600, &injector);
    match timeout_out {
        FreezeTickOutcome::TimeoutReleased {
            discarded_discrete,
            release_summary,
        } => {
            assert_eq!(discarded_discrete, 1);
            assert_eq!(release_summary.keys_released, 3);
        }
        other => panic!("expected TimeoutReleased at 600ms, got {other:?}"),
    }
    assert!(!controller.is_input_migration_frozen());
    assert_eq!(injector.release_all_calls.load(Ordering::Relaxed), 1);
    assert!(!injector.events.lock().unwrap().iter().any(|ev| matches!(
        ev,
        InputEvent::Key {
            hid: HidKeyCode(0x07),
            ..
        }
    )));
}

// ============================================================================
// Test 3: 64-Slot Overflow Stress Test (KeyUp/MouseUp Bitset Reconciliation + Wheel Coalescing)
// ============================================================================

#[test]
fn migration_freeze_overflow_stress_never_drops_key_up_or_mouse_up() {
    let bridge = Arc::new(HostDesktopBridge::new());
    let wd = Arc::new(PrivacyScreenWatchdog::default());
    let controller = build_test_controller(bridge, wd);
    let injector = RecordingInjector::new();

    // Pre-freeze: hold W (0x1A) and Left Mouse Button (0).
    controller
        .submit_session_input(
            InputEvent::Key {
                hid: HidKeyCode(0x1A),
                pressed: true,
                modifiers: 0,
            },
            10_000,
            &injector,
        )
        .unwrap();
    controller
        .submit_session_input(
            InputEvent::MouseButton {
                button: 0,
                pressed: true,
            },
            10_001,
            &injector,
        )
        .unwrap();

    // Freeze at t=10_010ms.
    controller.on_migration_start(88, PathState::PathMigrating, 10_010);

    // User immediately releases W and Left Mouse Button.
    controller
        .submit_session_input(
            InputEvent::Key {
                hid: HidKeyCode(0x1A),
                pressed: false,
                modifiers: 0,
            },
            10_015,
            &injector,
        )
        .unwrap();
    controller
        .submit_session_input(
            InputEvent::MouseButton {
                button: 0,
                pressed: false,
            },
            10_016,
            &injector,
        )
        .unwrap();

    // Flood 90 other key events + 90 high-rate scroll wheel events (> 64-slot ring capacity).
    for i in 0..90u8 {
        let hid = 0x04 + (i % 12); // A..L (never 0x1A 'W')
        let pressed = (i % 2) == 0;
        controller
            .submit_session_input(
                InputEvent::Key {
                    hid: HidKeyCode(hid),
                    pressed,
                    modifiers: 0,
                },
                10_020 + i as u64,
                &injector,
            )
            .unwrap();
        controller
            .submit_session_input(
                InputEvent::MouseWheel {
                    delta_x: 0,
                    delta_y: 120,
                },
                10_020 + i as u64,
                &injector,
            )
            .unwrap();
    }

    // Complete migration at t=10_150ms (140ms < 600ms).
    let summary = controller.on_migration_complete(10_150, &injector).unwrap();
    assert!(!summary.timed_out);
    assert!(summary.overflow_drops >= 28);
    assert!(summary.overflow_reconciled_keys >= 1);
    assert_eq!(summary.overflow_reconciled_mouse_buttons, 1);
    assert_eq!(summary.coalesced_wheel_dy, 120 * 90);
    assert_eq!(summary.flushed_wheel_events, 1);

    // Confirm both KeyUp(W) and MouseUp(Left) were injected so neither is stuck!
    let evs = injector.events.lock().unwrap();
    let w_released = evs.iter().any(|ev| {
        matches!(
            ev,
            InputEvent::Key {
                hid: HidKeyCode(0x1A),
                pressed: false,
                ..
            }
        )
    });
    let lmb_released = evs.iter().any(|ev| {
        matches!(
            ev,
            InputEvent::MouseButton {
                button: 0,
                pressed: false,
            }
        )
    });
    assert!(w_released, "evicted KeyUp(W) must be reconciled on migration recovery");
    assert!(lmb_released, "evicted MouseUp(left) must be reconciled on migration recovery");
}

// ============================================================================
// Test 4: Wake-on-LAN 3-Packet 102B Magic Burst & Illegal MAC Rejection
// ============================================================================

#[test]
fn wol_magic_burst_sends_exact_3_packets_over_udp_and_rejects_illegal_macs() {
    // Strict illegal MAC rejection
    assert!(matches!(
        parse_mac_address("00:00:00:00:00:00"),
        Err(WolError::ZeroMac)
    ));
    assert!(matches!(
        parse_mac_address("FF:FF:FF:FF:FF:FF"),
        Err(WolError::BroadcastMac)
    ));
    assert!(matches!(
        parse_mac_address("01:00:5E:12:34:56"),
        Err(WolError::MulticastMac)
    ));
    assert!(matches!(
        send_wol_magic_burst([0x00; 6], None, Duration::ZERO),
        Err(WolError::ZeroMac)
    ));
    assert!(matches!(
        send_wol_magic_burst([0xFF; 6], None, Duration::ZERO),
        Err(WolError::BroadcastMac)
    ));
    assert!(matches!(
        send_wol_magic_burst([0x03, 0x11, 0x22, 0x33, 0x44, 0x55], None, Duration::ZERO),
        Err(WolError::MulticastMac)
    ));

    // Real local UDP receiver verifying exactly 3 × 102B standard AMD Magic Packets
    let mac = parse_mac_address("02-42-AC-11-00-09").expect("valid unicast MAC");
    let expected_pkt = build_wol_magic_packet(mac.as_bytes()).expect("102B magic packet");
    assert_eq!(expected_pkt.len(), WOL_MAGIC_PACKET_BYTES);

    let listener = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    listener
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let target_addr = listener.local_addr().unwrap();

    // Register & trigger through StandbyDaemonController control plane
    let bridge = Arc::new(HostDesktopBridge::new());
    let wd = Arc::new(PrivacyScreenWatchdog::default());
    let controller = build_test_controller(bridge, wd);
    let dev_id = DeviceId([0x99; 16]);
    controller
        .register_wol_target(dev_id, mac.as_bytes(), Some(target_addr))
        .expect("register WOL target");

    let report = controller
        .trigger_wol_burst(&dev_id, Duration::from_millis(2))
        .expect("send 3-packet WOL burst");
    assert_eq!(report.packets_sent, WOL_BURST_COUNT);
    assert_eq!(report.bytes_per_packet, WOL_MAGIC_PACKET_BYTES);
    assert_eq!(report.total_bytes, 306);

    let mut rx_buf = [0u8; 256];
    for idx in 0..3 {
        let (n, _) = listener
            .recv_from(&mut rx_buf)
            .unwrap_or_else(|e| panic!("failed receiving WOL packet #{idx}: {e}"));
        assert_eq!(n, WOL_MAGIC_PACKET_BYTES);
        assert_eq!(&rx_buf[..WOL_MAGIC_PACKET_BYTES], &expected_pkt);
    }

    // Confirm no extra 4th packet was sent
    listener
        .set_read_timeout(Some(Duration::from_millis(30)))
        .unwrap();
    assert!(listener.recv_from(&mut rx_buf).is_err());
}

#[test]
fn v014_b4_host_privacy_modes_and_5s_cad_hotkey_watchdog_sla() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zb_daemon::{
        DesktopKind, PRIVACY_FORCE_RESTORE_MAX_MS, PRIVACY_HEARTBEAT_TIMEOUT_MS,
        PrivacyRestoreReason, PrivacyWatchdogConfig,
    };
    use zb_proto::{PrivacyMode, PrivacyRestoreCode, PrivacyScreensaverStyle};

    let restore_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&restore_hits);
    let wd = PrivacyScreenWatchdog::with_restore_callback(
        PrivacyWatchdogConfig::default(),
        move |_reason| {
            hits_clone.fetch_add(1, Ordering::SeqCst);
        },
    );

    // 1. Activate DisplayOff -> feed heartbeats -> stays active -> 5000ms silence forces restore <= 500ms.
    wd.activate_mode(
        PrivacyMode::DisplayOff,
        PrivacyScreensaverStyle::ObsidianShield,
        1_000,
    );
    assert!(wd.is_privacy_active());
    assert_eq!(wd.active_mode(), PrivacyMode::DisplayOff);
    wd.on_heartbeat(4_000);
    assert_eq!(wd.tick(8_999), None);
    assert!(wd.is_privacy_active());

    let reason = wd.tick(4_000 + PRIVACY_HEARTBEAT_TIMEOUT_MS);
    assert_eq!(reason, Some(PrivacyRestoreReason::HeartbeatTimeout));
    assert!(!wd.is_privacy_active());
    assert_eq!(wd.active_mode(), PrivacyMode::Off);
    assert_eq!(
        reason.unwrap().to_wire_code(),
        PrivacyRestoreCode::HeartbeatTimeout
    );
    assert!(wd.last_restore_latency_us() <= PRIVACY_FORCE_RESTORE_MAX_MS * 1_000);
    assert_eq!(restore_hits.load(Ordering::SeqCst), 1);

    // 2. Activate Screensaver with CustomImage -> emergency local hotkey forces restore <= 500ms.
    wd.activate_mode(
        PrivacyMode::Screensaver,
        PrivacyScreensaverStyle::CustomImage,
        20_000,
    );
    assert_eq!(wd.active_mode(), PrivacyMode::Screensaver);
    assert_eq!(wd.active_style(), PrivacyScreensaverStyle::CustomImage);
    assert!(wd.on_emergency_hotkey());
    assert!(!wd.is_privacy_active());
    assert_eq!(wd.last_restore_reason(), Some(PrivacyRestoreReason::EmergencyHotkey));
    assert!(wd.last_restore_latency_us() <= PRIVACY_FORCE_RESTORE_MAX_MS * 1_000);
    assert_eq!(restore_hits.load(Ordering::SeqCst), 2);

    // 3. Activate Screensaver -> 3x Ctrl+Alt+Del forces restore <= 500ms.
    wd.activate_mode(
        PrivacyMode::Screensaver,
        PrivacyScreensaverStyle::SystemMaintenance,
        30_000,
    );
    assert!(!wd.on_cad_pressed(30_100));
    assert!(!wd.on_cad_pressed(30_300));
    assert!(wd.on_cad_pressed(30_500));
    assert!(!wd.is_privacy_active());
    assert_eq!(
        wd.last_restore_reason(),
        Some(PrivacyRestoreReason::EmergencyCtrlAltDel)
    );
    assert_eq!(restore_hits.load(Ordering::SeqCst), 3);

    // 4. Activate DisplayOff -> UAC / Winlogon secure desktop switch forces restore <= 500ms.
    wd.activate_mode(
        PrivacyMode::DisplayOff,
        PrivacyScreensaverStyle::ObsidianShield,
        40_000,
    );
    assert!(wd.on_secure_desktop_transition(DesktopKind::UacSecure));
    assert!(!wd.is_privacy_active());
    assert_eq!(
        wd.last_restore_reason(),
        Some(PrivacyRestoreReason::SecureDesktopSwitch)
    );
    assert_eq!(restore_hits.load(Ordering::SeqCst), 4);
}
