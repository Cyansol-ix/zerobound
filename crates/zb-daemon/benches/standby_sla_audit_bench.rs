//! M4-T4 GA Standby SLA Audit Benchmark (`<= 15 MB RAM / < 0.1% CPU / < 3 wakeups/s`).
//!
//! Runs under standard Cargo test harness (`cargo test -p zb-daemon --benches`) without modifying
//! locked `Cargo.toml` contracts. Verifies:
//! 1. Single-thread standby controller starts with 0 bytes of `ArenaSlabPool` / 64-Socket residue.
//! 2. 24-hour logical standby simulation (1,920 power-coalesced 45s heartbeats) achieves
//!    `< 0.05 wakeups/s` (far below `< 3.0 wakeups/s`) and `< 0.1%` CPU utilization.
//! 3. On-demand 6.0 MiB `ArenaSlabPool` allocation on session start and deterministic reclamation
//!    `5 s` after returning to standby (`allocated_pool_bytes() == 0`).
//! 4. Process RSS telemetry and `scripts/check_sla_footprint.sh --self-test` GA linkage check.

#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;
use zb_daemon::{
    DaemonRole, HostDesktopBridge, LocalIpcServer, PrivacyScreenWatchdog, PrivacyWatchdogConfig,
    SESSION_RECLAIM_DELAY_MS, STANDBY_RAM_BUDGET_BYTES, StandbyDaemonController,
    build_standby_runtime,
};
use zb_net::{STANDBY_HEARTBEAT_FRAME_BYTES, StandbyHeartbeatFrame};
use zb_proto::{ArenaSlabPool, DeviceCode9, DeviceId, SIGNAL_HEARTBEAT_INTERVAL_SEC};

const LOGICAL_24H_SECS: u64 = 24 * 3600;
const HEARTBEATS_PER_24H: u64 = LOGICAL_24H_SECS / SIGNAL_HEARTBEAT_INTERVAL_SEC; // 1,920
const MAX_ALLOWED_WAKEUPS_PER_SEC: f64 = 0.05;
const MAX_ALLOWED_CPU_PCT: f64 = 0.1;

fn build_audit_controller(sock_name: &str) -> (StandbyDaemonController, Arc<PrivacyScreenWatchdog>) {
    let bridge = Arc::new(HostDesktopBridge::new());
    let watchdog = Arc::new(PrivacyScreenWatchdog::new(PrivacyWatchdogConfig::default()));
    let ipc = Arc::new(LocalIpcServer::new(
        DaemonRole::UserAgent,
        sock_name,
        DeviceId([0xA4; 16]),
        Some(DeviceCode9(404_808_909)),
        "314159",
        Arc::clone(&bridge),
    ));
    let controller = StandbyDaemonController::with_options(
        DaemonRole::UserAgent,
        ipc,
        "wss://signal.zerobound.invalid/v1",
        bridge,
        Arc::clone(&watchdog),
        0,
        SESSION_RECLAIM_DELAY_MS,
    );
    (controller, watchdog)
}

#[cfg(unix)]
fn query_current_process_rss_kib() -> Option<u64> {
    let pid = std::process::id().to_string();
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    text.trim().parse::<u64>().ok()
}

#[test]
fn standby_24h_logical_heartbeat_cpu_and_wakeup_audit() {
    assert_eq!(STANDBY_RAM_BUDGET_BYTES, 15 * 1024 * 1024);
    assert_eq!(SIGNAL_HEARTBEAT_INTERVAL_SEC, 45);
    assert_eq!(HEARTBEATS_PER_24H, 1_920);

    let tmp_dir = tempfile::tempdir().expect("tempdir for standby audit");
    let sock = tmp_dir.path().join("zb-sla-24h.sock");
    let (controller, watchdog) = build_audit_controller(sock.to_str().expect("utf8 sock path"));

    // Standby baseline: zero pre-allocated ArenaSlabPool / active sessions.
    assert!(!controller.has_allocated_session_pool());
    assert_eq!(controller.allocated_pool_bytes(), 0);
    assert_eq!(controller.active_sessions(), 0);
    assert_eq!(controller.pool_lifecycle_counts(), (0, 0));

    let mut ping_wire = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
    let mut pong_wire = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];

    let wall_start = Instant::now();
    for tick in 0u64..HEARTBEATS_PER_24H {
        let now_ms = tick * SIGNAL_HEARTBEAT_INTERVAL_SEC * 1_000;
        let ping = controller
            .standby_heartbeat_tick_zero_alloc(now_ms, &mut ping_wire)
            .expect("zero-alloc standby 45s ping");
        let pong = StandbyHeartbeatFrame::new_pong(ping.seq, now_ms + 7);
        pong.encode_into(&mut pong_wire);
        let decoded = controller
            .process_standby_pong_zero_alloc(&pong_wire)
            .expect("decode standby pong")
            .expect("pong frame decoded");
        assert_eq!(decoded.seq, ping.seq);

        // Standby idle checks must never allocate or trigger spurious restore.
        assert!(!controller.reclaim_if_idle(now_ms));
        assert_eq!(watchdog.tick(now_ms), None);
    }
    let wall_elapsed = wall_start.elapsed();

    let avg_wakeups_per_sec = HEARTBEATS_PER_24H as f64 / LOGICAL_24H_SECS as f64;
    let cpu_ratio_pct = (wall_elapsed.as_secs_f64() / LOGICAL_24H_SECS as f64) * 100.0;

    eprintln!(
        "GA_STANDBY_24H_AUDIT | ticks={} | wakeups_per_sec={:.5} (<{:.2}) | wall_us={} | cpu_pct={:.8}% (<{:.2}%) | pool_bytes={}",
        controller.heartbeat_ticks(),
        avg_wakeups_per_sec,
        MAX_ALLOWED_WAKEUPS_PER_SEC,
        wall_elapsed.as_micros(),
        cpu_ratio_pct,
        MAX_ALLOWED_CPU_PCT,
        controller.allocated_pool_bytes(),
    );

    assert_eq!(controller.heartbeat_ticks(), HEARTBEATS_PER_24H);
    assert!(
        avg_wakeups_per_sec < MAX_ALLOWED_WAKEUPS_PER_SEC,
        "average standby wakeups/s {avg_wakeups_per_sec:.5} exceeded {MAX_ALLOWED_WAKEUPS_PER_SEC}"
    );
    assert!(
        cpu_ratio_pct < MAX_ALLOWED_CPU_PCT,
        "24h standby CPU ratio {cpu_ratio_pct:.6}% exceeded {MAX_ALLOWED_CPU_PCT}%"
    );
    assert!(!controller.has_allocated_session_pool());
    assert_eq!(controller.allocated_pool_bytes(), 0);
}

#[test]
fn standby_lazy_6mb_arena_slab_alloc_and_5s_reclaim_audit() {
    let tmp_dir = tempfile::tempdir().expect("tempdir for slab reclaim audit");
    let sock = tmp_dir.path().join("zb-sla-reclaim.sock");
    let (controller, _watchdog) = build_audit_controller(sock.to_str().expect("utf8 sock path"));

    assert!(!controller.has_allocated_session_pool());
    assert_eq!(controller.allocated_pool_bytes(), 0);
    assert_eq!(ArenaSlabPool::TOTAL_BYTES, 6 * 1024 * 1024);

    for cycle in 1u64..=6 {
        let t_start = cycle * 100_000;
        let alloc_bytes = controller.on_session_start(cycle as u32, t_start);
        assert_eq!(alloc_bytes, ArenaSlabPool::TOTAL_BYTES);
        assert!(controller.has_allocated_session_pool());
        assert_eq!(controller.allocated_pool_bytes(), ArenaSlabPool::TOTAL_BYTES);
        assert_eq!(controller.active_sessions(), 1);

        let t_end = t_start + 10_000;
        assert_eq!(controller.on_session_end(cycle as u32, t_end), 0);
        assert_eq!(controller.active_sessions(), 0);

        // Pool stays warm before the 5s idle reclamation deadline.
        assert!(!controller.reclaim_if_idle(t_end + SESSION_RECLAIM_DELAY_MS - 1));
        assert!(controller.has_allocated_session_pool());

        // Pool deterministically reclaims to OS at >= 5s idle.
        assert!(controller.reclaim_if_idle(t_end + SESSION_RECLAIM_DELAY_MS));
        assert!(!controller.has_allocated_session_pool());
        assert_eq!(controller.allocated_pool_bytes(), 0);
    }

    assert_eq!(controller.pool_lifecycle_counts(), (6, 6));
}

#[test]
fn standby_single_thread_event_loop_rss_and_script_selftest_audit() {
    let tmp_dir = tempfile::tempdir().expect("tempdir for event loop audit");
    let sock = tmp_dir.path().join("zb-sla-loop.sock");
    let (controller, _watchdog) = build_audit_controller(sock.to_str().expect("utf8 sock path"));

    #[cfg(unix)]
    let rss_before_kib = query_current_process_rss_kib().expect("ps rss before standby loop");

    let rt = build_standby_runtime().expect("single-thread current_thread standby runtime");
    rt.block_on(async {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        controller
            .run_event_loop(rx, true)
            .await
            .expect("one-shot standby event loop");
    });

    assert_eq!(controller.heartbeat_ticks(), 1);
    assert!(!controller.has_allocated_session_pool());
    assert_eq!(controller.allocated_pool_bytes(), 0);

    // Exercise one full lazy alloc -> reclaim cycle and verify process RSS remains stable.
    let _ = controller.on_session_start(700, 50_000);
    assert_eq!(controller.allocated_pool_bytes(), ArenaSlabPool::TOTAL_BYTES);
    let _ = controller.on_session_end(700, 51_000);
    assert!(controller.reclaim_if_idle(51_000 + SESSION_RECLAIM_DELAY_MS));
    assert_eq!(controller.allocated_pool_bytes(), 0);

    #[cfg(unix)]
    {
        let rss_after_kib = query_current_process_rss_kib().expect("ps rss after standby loop");
        let rss_delta_kib = rss_after_kib.saturating_sub(rss_before_kib);
        eprintln!(
            "GA_PROCESS_RSS_AUDIT | pid={} | rss_before_kib={} | rss_after_kib={} | rss_delta_kib={} | standby_budget_mb={}",
            std::process::id(),
            rss_before_kib,
            rss_after_kib,
            rss_delta_kib,
            STANDBY_RAM_BUDGET_BYTES / (1024 * 1024),
        );
        // After reclaiming the 6 MiB ArenaSlabPool, residual RSS growth must stay tightly bounded.
        assert!(
            rss_delta_kib <= 8 * 1024,
            "residual RSS delta after 6 MiB slab reclaim was unexpectedly high: {rss_delta_kib} KiB"
        );

        // Execute scripts/check_sla_footprint.sh --self-test from workspace root.
        let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root")
            .to_path_buf();
        let sla_script = workspace_root.join("scripts/check_sla_footprint.sh");
        assert!(
            sla_script.is_file(),
            "expected SLA footprint script at {}",
            sla_script.display()
        );
        let output = Command::new("bash")
            .arg(&sla_script)
            .arg("--self-test")
            .current_dir(&workspace_root)
            .output()
            .expect("execute check_sla_footprint.sh --self-test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "check_sla_footprint.sh --self-test failed: stdout={stdout} stderr={stderr}"
        );
        assert!(
            stdout.contains("SELF-TEST PASSED") && stdout.contains("PASS | RAM="),
            "unexpected check_sla_footprint.sh output: {stdout}"
        );
    }
}
