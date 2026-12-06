//! M3-T5 Zero-Heap-Allocation Gate (`dhat`):
//! Verifies **EXACTLY `0` dynamic heap allocations** across:
//! 1. `MigrationInputFreezeBuffer` + `InputWatchdog` 0-RTT migration freeze, buffering,
//!    coalescing, deduplication, FIFO flush, and 600ms timeout `release_all_keys()`.
//! 2. `Session0DesktopSupervisor` desktop transitions (`Default -> UAC -> Default`), WTS events,
//!    SAS requests, and 40-byte `ZbIpcHeader` + `SvcDesktopControlPayload` binary encode/decode.
//! 3. `build_wol_magic_packet` 102-byte AMD Magic Packet construction.

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use std::sync::atomic::{AtomicUsize, Ordering};
use zb_daemon::{
    ObservedDesktop, Session0DesktopSupervisor, WtsSessionEvent, build_wol_magic_packet,
    decode_svc_control_frame,
};
use zb_input::{
    HidKeyCode, InputError, InputEvent, InputInjector, InputWatchdog, InputWatchdogPolicy,
    MigrationInputFreezeBuffer,
};
use zb_proto::PathState;

struct CountingZeroAllocInjector {
    injected: AtomicUsize,
    releases: AtomicUsize,
}

impl CountingZeroAllocInjector {
    const fn new() -> Self {
        Self {
            injected: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
        }
    }
}

impl InputInjector for CountingZeroAllocInjector {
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

#[test]
fn gate_m3_zero_dynamic_heap_allocations_migration_session0_and_wol() {
    let _profiler = dhat::Profiler::builder().testing().build();

    let mut watchdog = InputWatchdog::new(InputWatchdogPolicy::default(), 0);
    let mut freeze = MigrationInputFreezeBuffer::new();
    let injector = CountingZeroAllocInjector::new();
    let mut supervisor = Session0DesktopSupervisor::new(1);
    let mac = [0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE];

    let before = dhat::HeapStats::get();

    for iter in 0u64..1_000 {
        let base_ms = iter * 1_000;

        // 1. MigrationInputFreezeBuffer hot path: < 600ms recovery + >= 600ms timeout release
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x1A),
                    pressed: true,
                    modifiers: 0,
                },
                base_ms,
                &mut watchdog,
                &injector,
            )
            .expect("submit W");
        freeze.begin_freeze_with_watchdog(&mut watchdog, PathState::PathMigrating, base_ms + 10);
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x04),
                    pressed: true,
                    modifiers: 0,
                },
                base_ms + 20,
                &mut watchdog,
                &injector,
            )
            .expect("buffer A");
        freeze
            .submit(
                InputEvent::MouseMoveRel { dx: 5, dy: -3 },
                base_ms + 25,
                &mut watchdog,
                &injector,
            )
            .expect("buffer rel");
        freeze
            .submit(
                InputEvent::MouseWheel {
                    delta_x: 0,
                    delta_y: 120,
                },
                base_ms + 26,
                &mut watchdog,
                &injector,
            )
            .expect("buffer wheel");
        // Exercise 64-slot ring overflow + bitset reconciliation on every 50th iteration
        if iter % 50 == 0 {
            freeze
                .submit(
                    InputEvent::Key {
                        hid: HidKeyCode(0x1A),
                        pressed: false,
                        modifiers: 0,
                    },
                    base_ms + 27,
                    &mut watchdog,
                    &injector,
                )
                .expect("buffer KeyUp W");
            for k in 0..70u8 {
                freeze
                    .submit(
                        InputEvent::Key {
                            hid: HidKeyCode(0x05 + (k % 8)),
                            pressed: (k % 2) == 0,
                            modifiers: 0,
                        },
                        base_ms + 28,
                        &mut watchdog,
                        &injector,
                    )
                    .expect("overflow key");
            }
        }
        freeze
            .submit(
                InputEvent::MouseMoveAbs {
                    norm_x: 100_000,
                    norm_y: 200_000,
                },
                base_ms + 30,
                &mut watchdog,
                &injector,
            )
            .expect("buffer abs 1");
        freeze
            .submit(
                InputEvent::MouseMoveAbs {
                    norm_x: 500_000,
                    norm_y: 600_000,
                },
                base_ms + 35,
                &mut watchdog,
                &injector,
            )
            .expect("buffer abs 2");
        let summary = freeze
            .on_migration_complete(base_ms + 50, &mut watchdog, &injector)
            .expect("flush at 40ms");
        assert!(summary.flushed_discrete >= 1);
        assert_eq!(summary.dropped_stale_abs, 1);

        // Now force 600ms timeout release
        freeze.begin_freeze_with_watchdog(&mut watchdog, PathState::PathMigrating, base_ms + 100);
        let _ = freeze.tick(base_ms + 700, &mut watchdog, &injector);

        // 2. Session0DesktopSupervisor hot path (UAC switch + WTS + 40B binary IPC codec)
        let plan = supervisor
            .on_desktop_switch(ObservedDesktop::Uac, base_ms * 1_000, None, None)
            .expect("UAC transition");
        let (_hdr, _payload) =
            decode_svc_control_frame(plan.ipc_frame_bytes()).expect("decode 40B IPC frame");
        let _ = supervisor.complete_recovery(base_ms * 1_000 + 35_000, None);
        let _ = supervisor
            .on_wts_event(
                WtsSessionEvent::SessionUnlock,
                1,
                base_ms * 1_000 + 40_000,
                None,
                None,
            )
            .expect("WTS unlock");
        let _ = supervisor.complete_recovery(base_ms * 1_000 + 55_000, None);

        // 3. Stack-allocated 102-byte WOL Magic Packet build
        let pkt = build_wol_magic_packet(mac).expect("102B magic packet");
        assert_eq!(pkt[0], 0xFF);
    }

    let after = dhat::HeapStats::get();
    let delta_blocks = after.total_blocks - before.total_blocks;
    let delta_bytes = after.total_bytes - before.total_bytes;

    assert_eq!(
        delta_blocks, 0,
        "M3 migration freeze + Session 0 supervisor + WOL packet builder must incur 0 heap allocations"
    );
    assert_eq!(
        delta_bytes, 0,
        "M3 migration freeze + Session 0 supervisor + WOL packet builder must allocate 0 heap bytes"
    );
    assert_eq!(injector.releases.load(Ordering::Relaxed), 1_000);
}
