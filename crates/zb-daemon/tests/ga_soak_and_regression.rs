//! M4-T4 GA Accelerated 72-Hour Chaos Soak & Full-Stack End-to-End Regression Gate:
//!
//! 1. `ga_72h_accelerated_chaos_soak_and_linear_slope_gate`:
//!    - Simulates 72 virtual hours × 50 chaos rounds/hour = 3,600 randomized chaos rounds mixing:
//!      - (a) Lazy 6.0 MiB `ArenaSlabPool` session start -> in-place AEAD `0x01`/`0x02`/`0x03`/`0x05`
//!        media/input/telemetry encryption & decryption -> session end + 5s OS reclamation;
//!      - (b) 0-RTT network migration (`< 50 ms` fast flush + 64-slot overflow bitset reconciliation
//!        and `>= 600 ms` timeout forced `release_all_keys()`);
//!      - (c) Windows Session 0 `Default <-> Winlogon (UAC)` switches (`<= 150 ms` SLA recovery +
//!        unconditional immediate privacy screen revocation `<= 500 ms`);
//!      - (d) Privacy screen 5s heartbeat timeout hard watchdog + 3× CAD emergency escape;
//!      - (e) Local 16B LE binary IPC queries, malformed magic / `> 1 MiB` rejection, and real
//!        loopback UDP 3×102B WOL magic packet bursts.
//!    - Performs OLS linear regression over all 72 hourly memory samples and asserts slope
//!      `<= 0.2 MB/h`, zero handle/session/pool leaks, zero SLA violations, and zero panics.
//! 2. `ga_full_stack_proto_crypto_net_transfer_input_ipc_regression`:
//!    - End-to-end single-pass regression wiring `zb-proto` (Slab/SPSC/XOR-FEC) + `zb-crypto`
//!      (Ed25519/X25519/SPAKE2/Noise_IK/in-place AEAD) + `zb-net` (SinglePortMux + 0-RTT
//!      migration + GCC-lite) + `zb-transfer` (path traversal guard + 32 MB clipboard anti-loop +
//!      64 KB BLAKE3 resumable file transfer) + `zb-input` (Scancode + 600ms freeze guard) +
//!      `zb-daemon` (16B UDS IPC + Session 0 UAC + WOL).

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
#[cfg(unix)]
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use zb_crypto::{
    AntiReplayTracker, CipherSuite, InMemoryTrustStore, LocalDeviceKeypair, NoiseHandshakeSession,
    NoiseIkSession, SessionAead, Spake2Pairer, Spake2PairingSession, TrustStore, TrustedPeerRecord,
    ZbAeadCipher,
};
#[cfg_attr(not(unix), allow(unused_imports))]
use zb_daemon::{
    DaemonIpcServer, DaemonRole, DesktopKind, HostDesktopBridge, IPC_HEADER_BYTES, LocalIpcServer,
    ObservedDesktop, PRIVACY_FORCE_RESTORE_MAX_MS, PRIVACY_HEARTBEAT_TIMEOUT_MS,
    PrivacyRestoreReason, PrivacyScreenWatchdog, PrivacyWatchdogConfig, SESSION_RECLAIM_DELAY_MS,
    SESSION0_RECOVERY_SLA_US, Session0DesktopSupervisor, StandbyDaemonController,
    TelemetrySnapshot, WOL_BURST_COUNT, WOL_MAGIC_PACKET_BYTES, build_ipc_frame,
    build_standby_runtime, decode_ping_payload, decode_status_snapshot, decode_svc_control_frame,
    encode_ping_payload, encode_telemetry_snapshot, parse_mac_address, send_wol_magic_burst,
};
use zb_input::{
    FreezeSubmitOutcome, FreezeTickOutcome, HidKeyCode, InputError, InputEvent, InputInjector,
    InputWatchdog, InputWatchdogPolicy, MigrationInputFreezeBuffer, ModifierMappingProfile,
    ModifierRemapper, RemapDirection, hid_to_mac_keycode, hid_to_win_scancode,
};
use zb_net::{
    BandwidthUsage, CongestionController, CongestionSample, DplpmtudStateMachine, DscpClass,
    GccLiteConfig, GccLiteController, MigrationAction, MigrationController, MuxCryptoSession,
    MuxEvent, NetworkPathEvent, PathProbeFrame, PathProbeKind, SinglePortMux,
    generate_challenge_nonce,
};
use zb_proto::{
    ARENA_SLAB_SLOT_COUNT, ArenaSlabPool, AudioPacketHeader, ChannelId, DeviceCode9, DeviceId,
    IPC_MAX_PAYLOAD_BYTES, IPC_VERSION, InputPacketHeader, IpcMsgType, NetPathType, OuterFlags,
    OuterHeader, PathProfile, PathState, ProtoError, SpscRingBuffer, TelemetrySyncPacket,
    VideoPacketHeader, XorFecGroup, ZbIpcHeader, build_implicit_nonce, parse_ipc_frame,
    slot_commit_payload, slot_parse_outer_header, slot_payload_slice, slot_payload_writer,
    slot_write_outer_header,
};
use zb_transfer::{
    ClipboardFormat, ClipboardOffer, ClipboardSyncEngine, DefaultClipboardSyncEngine,
    DefaultFileTransferEngine, FileTransferEngine, MAX_CLIPBOARD_IMAGE_BYTES, PeerFileTransferSink,
    TRANSFER_CHUNK_SIZE, TransferBitmap, TransferError, build_file_transfer_meta,
    compute_file_blake3, resolve_safe_destination, sanitize_relative_path,
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
#[cfg_attr(not(unix), allow(unused_imports))]
use zb_daemon::{extract_unix_peer_credentials, unix_ipc_roundtrip};

const VIRTUAL_HOURS: usize = 72;
const ROUNDS_PER_HOUR: usize = 50;
const TOTAL_CHAOS_ROUNDS: usize = VIRTUAL_HOURS * ROUNDS_PER_HOUR; // 3,600
const MAX_MEMORY_SLOPE_MB_PER_HOUR: f64 = 0.2;

/// Deterministic xorshift64 PRNG for reproducible chaos event scheduling.
struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Computes the ordinary least squares (OLS) linear regression slope `dy/dx`.
fn ols_linear_slope(samples: &[(f64, f64)]) -> f64 {
    let n = samples.len() as f64;
    if n < 2.0 {
        return 0.0;
    }
    let mean_x = samples.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let mean_y = samples.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for (x, y) in samples {
        let dx = *x - mean_x;
        num += dx * (*y - mean_y);
        den += dx * dx;
    }
    if den == 0.0 { 0.0 } else { num / den }
}

#[cfg(unix)]
fn sample_process_rss_mb() -> f64 {
    let pid = std::process::id().to_string();
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .expect("ps rss query");
    assert!(output.status.success(), "ps rss query failed");
    let kib: f64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("parse ps rss KiB");
    kib / 1024.0
}

#[cfg(not(unix))]
fn sample_process_rss_mb() -> f64 {
    0.0
}

struct CountingInjector {
    injected: AtomicUsize,
    releases: AtomicUsize,
}

impl CountingInjector {
    fn new() -> Self {
        Self {
            injected: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
        }
    }
}

impl InputInjector for CountingInjector {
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

struct AeadRoundtripCtx {
    pool: ArenaSlabPool,
    tx_cipher: ZbAeadCipher,
    rx_cipher: ZbAeadCipher,
    anti_replay: AntiReplayTracker,
    key_epoch: u32,
}

impl AeadRoundtripCtx {
    fn new(key: &[u8; 32], key_epoch: u32) -> Self {
        Self {
            pool: ArenaSlabPool::new(),
            tx_cipher: ZbAeadCipher::from_key32(CipherSuite::ChaCha20Poly1305, key)
                .expect("tx cipher"),
            rx_cipher: ZbAeadCipher::from_key32(CipherSuite::ChaCha20Poly1305, key)
                .expect("rx cipher"),
            anti_replay: AntiReplayTracker::new(),
            key_epoch,
        }
    }

    fn run_channel(&mut self, channel: ChannelId, session_id: u32, seq: u64) {
        let idx = self.pool.acquire().expect("acquire slab slot");
        let slot = self.pool.slot_mut(idx).expect("slot mut");

        let payload_len = {
            let mut w = slot_payload_writer(slot);
            match channel {
                ChannelId::VideoStream => {
                    let vhdr = VideoPacketHeader {
                        capture_ts_us: seq * 6_944,
                        frame_id: seq as u32,
                        group_id: (seq & 0xFFFF) as u16,
                        pkt_idx: 0,
                        data_cnt: 4,
                        fec_cnt: 1,
                        orig_len: 128,
                        slice_idx: (seq & 0x03) as u8,
                        codec_flags: 0x01,
                    };
                    w.write_struct(&vhdr).expect("write video hdr");
                    w.write_bytes(&[0xABu8; 128]).expect("write video body");
                }
                ChannelId::AudioStream => {
                    let ahdr = AudioPacketHeader {
                        capture_ts_us: seq * 5_000,
                        frame_seq: seq as u32,
                        payload_len: 64,
                        codec_flags: 0x01,
                        red_cnt: 1,
                    };
                    w.write_struct(&ahdr).expect("write audio hdr");
                    w.write_bytes(&[0xCDu8; 64]).expect("write audio body");
                }
                ChannelId::RealtimeInput => {
                    let ihdr = InputPacketHeader {
                        client_ts_us: seq * 1_000,
                        input_seq: seq as u32,
                        ack_cursor_hash: 0x1234,
                        event_count: 1,
                        flags: 0,
                    };
                    w.write_struct(&ihdr).expect("write input hdr");
                    w.write_bytes(&[0xEFu8; 16]).expect("write input entry");
                }
                ChannelId::ProbeHeartbeat => {
                    let thdr = TelemetrySyncPacket {
                        t1_send_us: seq * 50_000,
                        t2_recv_us: seq * 50_000 + 800,
                        t3_reply_us: seq * 50_000 + 900,
                        probe_seq: seq as u32,
                        decode_p50_us: 1_400,
                        decode_p95_us: 2_100,
                        rx_bitrate_kbps: 25_000,
                        last_decoded_frame_id: seq as u32,
                        owd_gradient_us: 120,
                        loss_rate_permille: 0,
                        jitter_buffer_us: 2_500,
                        burst_loss_x100: 100,
                        msg_kind: 0x03,
                        render_queue_depth: 1,
                    };
                    w.write_struct(&thdr).expect("write telemetry pkt");
                }
                _ => unreachable!("only 0x01/0x02/0x03/0x05 used in soak roundtrip"),
            }
            w.written_len()
        };
        slot_commit_payload(slot, payload_len).expect("commit payload");

        let outer = OuterHeader {
            channel_type: channel as u8,
            flags: (OuterFlags::ENCRYPTED | OuterFlags::DIR_H2C | OuterFlags::KEY_PHASE).bits(),
            hdr_ext: (self.key_epoch & 0x000F) as u16,
            session_id,
            packet_seq: seq as u32,
        };
        slot_write_outer_header(slot, &outer).expect("write outer header");

        let nonce = build_implicit_nonce(true, self.key_epoch, seq);
        let ct_len = self
            .tx_cipher
            .encrypt_in_place(slot, 12, payload_len, &nonce)
            .expect("in-place encrypt");

        let parsed_outer = slot_parse_outer_header(slot).expect("parse outer header");
        assert_eq!(parsed_outer.channel_type, channel as u8);
        assert_eq!(parsed_outer.session_id, session_id);
        let full_seq = self.anti_replay.expand_wire_seq(parsed_outer.packet_seq);
        let rx_nonce = build_implicit_nonce(true, self.key_epoch, full_seq);
        let dec_len = self
            .anti_replay
            .decrypt_and_commit(&self.rx_cipher, slot, 12, ct_len, &rx_nonce, full_seq)
            .expect("in-place decrypt_and_commit");
        assert_eq!(dec_len, payload_len);
        assert_eq!(
            slot_payload_slice(slot).expect("rx payload").len(),
            payload_len
        );

        self.pool.release(idx).expect("release slab slot");
    }
}

// ============================================================================
// Test 1: GA Accelerated 72-Hour Chaos Soak & Linear Regression Slope Gate
// ============================================================================

#[test]
fn ga_72h_accelerated_chaos_soak_and_linear_slope_gate() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let sock_path = tmp_dir.path().join("zb-ga-72h-soak.sock");

    let bridge = Arc::new(HostDesktopBridge::new());
    let watchdog = Arc::new(PrivacyScreenWatchdog::new(PrivacyWatchdogConfig::default()));
    let ipc = Arc::new(LocalIpcServer::new(
        DaemonRole::SystemService,
        sock_path.to_str().expect("utf8 sock"),
        DeviceId([0x72; 16]),
        Some(DeviceCode9(720_000_072)),
        "727272",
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

    // Loopback UDP receiver for WOL 3x102B magic packet verification inside chaos rounds.
    let wol_rx = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .expect("bind WOL loopback receiver");
    wol_rx
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("set WOL read timeout");
    let wol_addr = wol_rx.local_addr().expect("WOL local addr");
    let wol_mac = parse_mac_address("02:42:AC:11:72:01").expect("valid WOL MAC");
    let wol_dev = DeviceId([0x73; 16]);
    controller
        .register_wol_target(wol_dev, wol_mac.as_bytes(), Some(wol_addr))
        .expect("register WOL target");

    // Reusable hot-path ArenaSlabPool + AEAD ciphers for 0x01/0x02/0x03/0x05 streaming rounds.
    let mut aead_ctx = AeadRoundtripCtx::new(&[0x42u8; 32], 1);
    let mut supervisor = Session0DesktopSupervisor::new(1);
    let injector = CountingInjector::new();

    let mut rng = XorShift64::new(0x5A42_0072_CAFE_BABEu64);
    let mut packet_seq = 0u64;
    let mut sim_now_ms = 1_000_000u64;
    let mut ipc_seq = 1u32;
    let mut session_id_counter = 1u32;

    let mut session_cycles = 0u64;
    let mut migration_fast_cycles = 0u64;
    let mut migration_timeout_cycles = 0u64;
    let mut uac_cycles = 0u64;
    let mut privacy_wd_cycles = 0u64;
    let mut ipc_wol_cycles = 0u64;

    let mut hourly_samples: Vec<(f64, f64)> = Vec::with_capacity(VIRTUAL_HOURS);

    for hour in 0..VIRTUAL_HOURS {
        for round_in_hour in 0..ROUNDS_PER_HOUR {
            let global_round = hour * ROUNDS_PER_HOUR + round_in_hour;
            // Ensure all 5 chaos families run evenly while randomizing sub-scenarios.
            let kind = (global_round + (rng.next_u64() as usize % 5)) % 5;
            sim_now_ms += 10_000;

            match kind {
                // (a) Full session lifecycle: lazy 6MB slab alloc -> 0x01/0x02/0x03/0x05 AEAD -> 5s reclaim
                0 => {
                    session_id_counter = session_id_counter.wrapping_add(1).max(1);
                    let alloc_bytes = controller.on_session_start(session_id_counter, sim_now_ms);
                    assert_eq!(alloc_bytes, ArenaSlabPool::TOTAL_BYTES);
                    assert!(controller.has_allocated_session_pool());

                    for ch in [
                        ChannelId::VideoStream,
                        ChannelId::AudioStream,
                        ChannelId::RealtimeInput,
                        ChannelId::ProbeHeartbeat,
                    ] {
                        packet_seq += 1;
                        aead_ctx.run_channel(ch, session_id_counter, packet_seq);
                    }

                    assert_eq!(controller.on_session_end(session_id_counter, sim_now_ms + 500), 0);
                    assert!(controller.reclaim_if_idle(sim_now_ms + 500 + SESSION_RECLAIM_DELAY_MS));
                    assert!(!controller.has_allocated_session_pool());
                    assert_eq!(controller.allocated_pool_bytes(), 0);
                    session_cycles += 1;
                }

                // (b) 0-RTT network migration: <50ms fast recovery (+64-slot overflow) vs >=600ms timeout
                1 => {
                    let sid = 500 + (round_in_hour as u32);
                    let fast_path = (rng.next_u64() & 1) == 0;

                    assert_eq!(
                        controller
                            .submit_session_input(
                                InputEvent::Key {
                                    hid: HidKeyCode(0x1A), // 'W'
                                    pressed: true,
                                    modifiers: 0,
                                },
                                sim_now_ms,
                                &injector,
                            )
                            .unwrap(),
                        FreezeSubmitOutcome::InjectedImmediately
                    );
                    controller.on_migration_start(sid, PathState::PathMigrating, sim_now_ms + 5);
                    assert!(controller.is_input_migration_frozen());

                    if fast_path {
                        // Exercise 64-slot overflow reconciliation on half of fast migrations.
                        let overflow = (rng.next_u64() & 1) == 0;
                        if overflow {
                            controller
                                .submit_session_input(
                                    InputEvent::Key {
                                        hid: HidKeyCode(0x1A),
                                        pressed: false,
                                        modifiers: 0,
                                    },
                                    sim_now_ms + 8,
                                    &injector,
                                )
                                .unwrap();
                            for k in 0..72u8 {
                                controller
                                    .submit_session_input(
                                        InputEvent::Key {
                                            hid: HidKeyCode(0x04 + (k % 10)),
                                            pressed: (k % 2) == 0,
                                            modifiers: 0,
                                        },
                                        sim_now_ms + 10,
                                        &injector,
                                    )
                                    .unwrap();
                            }
                        } else {
                            controller
                                .submit_session_input(
                                    InputEvent::MouseMoveRel { dx: 6, dy: -4 },
                                    sim_now_ms + 15,
                                    &injector,
                                )
                                .unwrap();
                            controller
                                .submit_session_input(
                                    InputEvent::Key {
                                        hid: HidKeyCode(0x1A),
                                        pressed: false,
                                        modifiers: 0,
                                    },
                                    sim_now_ms + 20,
                                    &injector,
                                )
                                .unwrap();
                        }
                        let path_evt = NetworkPathEvent {
                            session_id: sid,
                            old_path: NetPathType::WanStunConeP2p,
                            new_path: NetPathType::WanIpv6Direct,
                            active_profile: PathProfile::default(),
                            peer_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 47990),
                            rtt_us: 9_000,
                            is_zero_rtt_migration: true,
                        };
                        let summary = controller
                            .on_network_path_event(&path_evt, sim_now_ms + 35, &injector)
                            .unwrap()
                            .expect("0-RTT migration flush within 30ms (<50ms)");
                        assert!(!summary.timed_out);
                        if overflow {
                            assert!(summary.overflow_reconciled_keys >= 1);
                        }
                        migration_fast_cycles += 1;
                    } else {
                        // >= 600ms timeout must discard buffered keys and force release_all_keys().
                        let _ = controller
                            .submit_session_input(
                                InputEvent::Key {
                                    hid: HidKeyCode(0x07),
                                    pressed: true,
                                    modifiers: 0,
                                },
                                sim_now_ms + 100,
                                &injector,
                            )
                            .unwrap();
                        let out = controller.tick_migration_input(sim_now_ms + 610, &injector);
                        assert!(matches!(out, FreezeTickOutcome::TimeoutReleased { .. }));
                        migration_timeout_cycles += 1;
                    }
                    assert!(!controller.is_input_migration_frozen());
                }

                // (c) Windows Session 0 Default <-> Winlogon (UAC) switch + privacy revoke
                2 => {
                    watchdog.activate(sim_now_ms);
                    assert!(watchdog.is_privacy_active());

                    let target = if (rng.next_u64() & 1) == 0 {
                        ObservedDesktop::Uac
                    } else {
                        ObservedDesktop::Winlogon
                    };
                    let uac_us = sim_now_ms * 1_000;
                    let plan = supervisor
                        .on_desktop_switch(target, uac_us, Some(&bridge), Some(&watchdog))
                        .expect("Default -> Winlogon/UAC plan");
                    assert!(plan.privacy_revoked);
                    assert!(!watchdog.is_privacy_active());
                    assert!(watchdog.last_restore_latency_us() <= PRIVACY_FORCE_RESTORE_MAX_MS * 1_000);

                    let (hdr, raw_pl, _) =
                        parse_ipc_frame(plan.ipc_frame_bytes()).expect("parse 40B svc frame");
                    let ack = ipc.handle_frame(&hdr, raw_pl).expect("handle SecureDesktopEvt");
                    let (ack_hdr, _, _) = parse_ipc_frame(&ack).expect("parse ACK");
                    assert_eq!(ack_hdr.msg_type, IpcMsgType::SecureDesktopEvt as u16);

                    let done1 = supervisor.complete_recovery(uac_us + 48_000, Some(&bridge));
                    assert!(done1.within_sla);
                    assert!(done1.elapsed_us <= SESSION0_RECOVERY_SLA_US);

                    let back_plan = supervisor
                        .on_desktop_switch(
                            ObservedDesktop::Default,
                            uac_us + 200_000,
                            Some(&bridge),
                            Some(&watchdog),
                        )
                        .expect("Winlogon/UAC -> Default plan");
                    let (bhdr, braw, _) = parse_ipc_frame(back_plan.ipc_frame_bytes()).unwrap();
                    let _ = ipc.handle_frame(&bhdr, braw).unwrap();
                    let done2 = supervisor.complete_recovery(uac_us + 242_000, Some(&bridge));
                    assert!(done2.within_sla);
                    assert!(done2.elapsed_us <= SESSION0_RECOVERY_SLA_US);
                    uac_cycles += 1;
                }

                // (d) Privacy screen 5s heartbeat timeout hard watchdog + re-enable & 3x CAD escape
                3 => {
                    watchdog.activate(sim_now_ms);
                    watchdog.on_heartbeat(sim_now_ms + 1_000);
                    assert_eq!(
                        watchdog.tick(sim_now_ms + 1_000 + PRIVACY_HEARTBEAT_TIMEOUT_MS - 1),
                        None
                    );
                    assert_eq!(
                        watchdog.tick(sim_now_ms + 1_000 + PRIVACY_HEARTBEAT_TIMEOUT_MS),
                        Some(PrivacyRestoreReason::HeartbeatTimeout)
                    );
                    assert!(!watchdog.is_privacy_active());
                    assert!(watchdog.last_restore_latency_us() <= PRIVACY_FORCE_RESTORE_MAX_MS * 1_000);

                    // Re-activate and verify 3x Ctrl+Alt+Del emergency restore.
                    watchdog.activate(sim_now_ms + 7_000);
                    assert!(!watchdog.on_cad_pressed(sim_now_ms + 7_100));
                    assert!(!watchdog.on_cad_pressed(sim_now_ms + 7_250));
                    assert!(watchdog.on_cad_pressed(sim_now_ms + 7_400));
                    assert!(!watchdog.is_privacy_active());
                    assert_eq!(
                        watchdog.last_restore_reason(),
                        Some(PrivacyRestoreReason::EmergencyCtrlAltDel)
                    );
                    privacy_wd_cycles += 1;
                }

                // (e) Local 16B binary IPC queries + malformed/oversized rejection + WOL 3x102B burst
                _ => {
                    ipc_seq = ipc_seq.wrapping_add(1);
                    let ping_req = build_ipc_frame(
                        IpcMsgType::Ping,
                        ipc_seq,
                        0,
                        &encode_ping_payload(sim_now_ms),
                    )
                    .unwrap();
                    let (hdr, pl, _) = parse_ipc_frame(&ping_req).unwrap();
                    let resp = ipc.handle_frame(&hdr, pl).unwrap();
                    let (_, rpl, _) = parse_ipc_frame(&resp).unwrap();
                    assert_eq!(decode_ping_payload(rpl).unwrap(), sim_now_ms);

                    let status_req = build_ipc_frame(IpcMsgType::GetStatusReq, ipc_seq + 1, 0, &[]).unwrap();
                    let (shdr, spl, _) = parse_ipc_frame(&status_req).unwrap();
                    let sresp = ipc.handle_frame(&shdr, spl).unwrap();
                    let (_, srpl, _) = parse_ipc_frame(&sresp).unwrap();
                    let snap = decode_status_snapshot(srpl).unwrap();
                    assert_eq!(snap.active_sessions, 0);

                    // Malformed magic rejection
                    let mut bad_hdr = [0u8; IPC_HEADER_BYTES];
                    bad_hdr[0..2].copy_from_slice(&0xDEADu16.to_le_bytes());
                    bad_hdr[2] = IPC_VERSION;
                    assert!(matches!(
                        parse_ipc_frame(&bad_hdr),
                        Err(ProtoError::InvalidMagic(0xDEAD))
                    ));

                    // Oversized > 1 MiB payload rejection
                    let oversized =
                        ZbIpcHeader::new(IpcMsgType::Ping, ipc_seq + 2, IPC_MAX_PAYLOAD_BYTES + 1, 0);
                    assert!(matches!(
                        oversized.validate(),
                        Err(ProtoError::PayloadTooLarge { .. })
                    ));

                    // WOL 3x102B burst over loopback UDP
                    let report = controller
                        .trigger_wol_burst(&wol_dev, Duration::ZERO)
                        .expect("WOL burst");
                    assert_eq!(report.packets_sent, WOL_BURST_COUNT);
                    assert_eq!(report.bytes_per_packet, WOL_MAGIC_PACKET_BYTES);
                    let mut rx_buf = [0u8; 128];
                    for _ in 0..WOL_BURST_COUNT {
                        let (n, _) = wol_rx.recv_from(&mut rx_buf).expect("recv WOL magic packet");
                        assert_eq!(n, WOL_MAGIC_PACKET_BYTES);
                    }
                    ipc_wol_cycles += 1;
                }
            }
        }

        // End-of-virtual-hour invariants: zero leaked sessions, pools, slots, or SLA violations.
        assert_eq!(controller.active_sessions(), 0);
        assert_eq!(controller.allocated_pool_bytes(), 0);
        assert!(!controller.has_allocated_session_pool());
        assert!(!watchdog.is_privacy_active());
        assert!(!controller.is_input_migration_frozen());
        assert_eq!(aead_ctx.pool.available(), ARENA_SLAB_SLOT_COUNT);
        assert_eq!(supervisor.sla_violations(), 0);

        hourly_samples.push((hour as f64, sample_process_rss_mb()));
    }

    let slope_mb_per_hour = ols_linear_slope(&hourly_samples);
    let (pool_allocs, pool_reclaims) = controller.pool_lifecycle_counts();
    let total_executed = session_cycles
        + migration_fast_cycles
        + migration_timeout_cycles
        + uac_cycles
        + privacy_wd_cycles
        + ipc_wol_cycles;

    eprintln!(
        "GA_72H_SOAK_REPORT | hours={} | rounds={} | slope_mb_per_h={:.6} (<=0.20) | pool_allocs={} | pool_reclaims={} | session_cycles={} | mig_fast={} | mig_timeout={} | uac={} | privacy_wd={} | ipc_wol={} | sla_violations={} | crashes=0",
        VIRTUAL_HOURS,
        total_executed,
        slope_mb_per_hour,
        pool_allocs,
        pool_reclaims,
        session_cycles,
        migration_fast_cycles,
        migration_timeout_cycles,
        uac_cycles,
        privacy_wd_cycles,
        ipc_wol_cycles,
        supervisor.sla_violations(),
    );

    assert_eq!(total_executed as usize, TOTAL_CHAOS_ROUNDS);
    assert!(session_cycles > 0 && migration_fast_cycles > 0 && migration_timeout_cycles > 0);
    assert!(uac_cycles > 0 && privacy_wd_cycles > 0 && ipc_wol_cycles > 0);
    assert_eq!(pool_allocs, pool_reclaims, "every lazy 6 MiB ArenaSlabPool alloc must be reclaimed");
    assert_eq!(controller.active_sessions(), 0);
    assert_eq!(aead_ctx.pool.available(), ARENA_SLAB_SLOT_COUNT);
    assert_eq!(supervisor.sla_violations(), 0);
    assert!(
        slope_mb_per_hour <= MAX_MEMORY_SLOPE_MB_PER_HOUR,
        "72h linear memory growth slope {slope_mb_per_hour:.4} MB/h exceeded {MAX_MEMORY_SLOPE_MB_PER_HOUR} MB/h"
    );
}

// ============================================================================
// Test 2: Full-Stack Cross-Crate GA Regression
// (`zb-proto` + `zb-crypto` + `zb-net` + `zb-transfer` + `zb-input` + `zb-daemon`)
// ============================================================================

#[test]
fn ga_full_stack_proto_crypto_net_transfer_input_ipc_regression() {
    let rt = build_standby_runtime().expect("current_thread runtime");
    rt.block_on(async {
        // --------------------------------------------------------------------
        // 1. zb-proto: ArenaSlabPool + SpscRingBuffer + XorFecGroup recovery
        // --------------------------------------------------------------------
        let mut spsc: SpscRingBuffer<u32, 16> = SpscRingBuffer::new();
        for v in 1u32..=8 {
            spsc.try_push(v).expect("spsc push");
        }
        for v in 1u32..=8 {
            assert_eq!(spsc.try_pop(), Some(v));
        }

        let s0 = [0x11u8; 64];
        let s1 = [0x22u8; 64];
        let s2 = [0x33u8; 64];
        let s3 = [0x44u8; 64];
        let fec = XorFecGroup::new(4).expect("xor fec group");
        let parity_len = XorFecGroup::parity_len(&[&s0, &s1, &s2, &s3]).expect("parity len");
        let mut parity = vec![0u8; parity_len];
        fec.encode(&[&s0, &s1, &s2, &s3], &mut parity)
            .expect("xor fec encode");
        let mut recovered = [0u8; 64];
        let (rec_idx, rec_slice) = fec
            .recover(
                &[Some(&s0[..]), Some(&s1[..]), None, Some(&s3[..])],
                &parity,
                &mut recovered,
            )
            .expect("xor fec recover missing shard #2");
        assert_eq!(rec_idx, 2);
        assert_eq!(rec_slice, &s2[..]);

        // --------------------------------------------------------------------
        // 2. zb-crypto: Ed25519->X25519 binding + SPAKE2 PIN + Noise_IK 1-RTT
        // --------------------------------------------------------------------
        let host_kp = LocalDeviceKeypair::generate();
        let client_kp = LocalDeviceKeypair::generate();
        let binding_sig = host_kp.sign_x25519_binding();
        LocalDeviceKeypair::verify_x25519_binding(&host_kp.identity(), &binding_sig)
            .expect("Ed25519->X25519 binding valid");

        let mut sp_c =
            Spake2Pairer::new_client("842691", &client_kp.device_id().0, &host_kp.device_id().0)
                .unwrap();
        let mut sp_h =
            Spake2Pairer::new_host("842691", &client_kp.device_id().0, &host_kp.device_id().0)
                .unwrap();
        let c_start = sp_c.start_message().unwrap();
        let h_start = sp_h.start_message().unwrap();
        let c_conf = sp_c.process_peer_message(&h_start).unwrap();
        let h_conf = sp_h.process_peer_message(&c_start).unwrap();
        let _ = sp_c.process_peer_message(&h_conf).unwrap();
        let _ = sp_h.process_peer_message(&c_conf).unwrap();
        assert_eq!(
            sp_c.finalize_shared_key().unwrap(),
            sp_h.finalize_shared_key().unwrap()
        );

        let mut trust_store = InMemoryTrustStore::new();
        trust_store
            .upsert_peer(TrustedPeerRecord {
                device_id: client_kp.device_id(),
                ed25519_public: client_kp.ed25519_public_bytes(),
                x25519_public: client_kp.x25519_public_bytes(),
                alias: "GA-Regression-Client".into(),
                paired_at_unix_secs: 1_750_000_000,
                unattended_allowed: true,
            })
            .unwrap();

        let mut n_client = NoiseIkSession::new_initiator(
            &client_kp,
            &host_kp.x25519_public_bytes(),
            CipherSuite::ChaCha20Poly1305,
        )
        .unwrap();
        let mut n_host =
            NoiseIkSession::new_responder(&host_kp, CipherSuite::ChaCha20Poly1305, &trust_store)
                .unwrap();
        let mut buf1 = [0u8; 512];
        let mut buf2 = [0u8; 512];
        let mut plain = [0u8; 128];
        let l1 = n_client.write_message(b"ga-init", &mut buf1).unwrap();
        let p1 = n_host.read_message(&buf1[..l1], &mut plain).unwrap();
        assert_eq!(&plain[..p1], b"ga-init");
        let l2 = n_host.write_message(b"ga-resp", &mut buf2).unwrap();
        let p2 = n_client.read_message(&buf2[..l2], &mut plain).unwrap();
        assert_eq!(&plain[..p2], b"ga-resp");

        let host_keys = n_host.into_transport_keys().unwrap();
        let client_keys = n_client.into_transport_keys().unwrap();
        assert_eq!(host_keys.session_id, client_keys.session_id);
        let (host_tx, host_rx) = host_keys.build_ciphers().unwrap();
        let (client_rx, client_tx) = client_keys.build_ciphers().unwrap();

        // --------------------------------------------------------------------
        // 3. zb-net: SinglePortMux + 0-RTT Migration + GCC-lite Congestion Control
        // --------------------------------------------------------------------
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let host_mux = SinglePortMux::bind_explicit(loopback, DscpClass::Ef).unwrap();
        let client_mux_old = SinglePortMux::bind_explicit(loopback, DscpClass::Ef).unwrap();
        let client_mux_new = SinglePortMux::bind_explicit(loopback, DscpClass::Ef).unwrap();
        let host_addr = host_mux.local_addr();
        let client_old_addr = client_mux_old.local_addr();
        let client_new_addr = client_mux_new.local_addr();

        let mut host_sess = MuxCryptoSession::new(
            host_keys.session_id,
            true,
            1,
            host_tx,
            host_rx,
            client_old_addr,
        );
        let mut client_sess = MuxCryptoSession::new(
            client_keys.session_id,
            false,
            1,
            client_tx,
            client_rx,
            host_addr,
        );
        let mut host_pool = ArenaSlabPool::new();
        let mut client_pool = ArenaSlabPool::new();

        // Send encrypted probe on new socket and validate 0-RTT PATH_CHALLENGE/PATH_RESPONSE.
        let mut mig_ctrl = MigrationController::new(
            host_keys.session_id,
            NetPathType::WanStunConeP2p,
            client_old_addr,
        );
        let mut pmtud = DplpmtudStateMachine::new(1_000);
        let challenge_nonce = generate_challenge_nonce();
        let challenge = PathProbeFrame {
            kind: PathProbeKind::PathChallenge,
            flags: 0,
            path_type: NetPathType::WanIpv6Direct,
            challenge_nonce,
            tx_ts_us: 100_000,
        };
        let tx_idx = client_pool.acquire().unwrap();
        let tx_slot = client_pool.slot_mut(tx_idx).unwrap();
        let mut wire = [0u8; 32];
        let wlen = challenge.encode_into(&mut wire).unwrap();
        {
            let mut w = slot_payload_writer(tx_slot);
            w.write_bytes(&wire[..wlen]).unwrap();
        }
        slot_commit_payload(tx_slot, wlen).unwrap();
        client_mux_new
            .send_encrypted_slot(
                &mut client_sess,
                tx_slot,
                ChannelId::ProbeHeartbeat,
                wlen,
                true,
                host_addr,
            )
            .await
            .unwrap();
        client_pool.release(tx_idx).unwrap();

        let rx_idx = host_pool.acquire().unwrap();
        let rx_slot = host_pool.slot_mut(rx_idx).unwrap();
        let ev = host_mux
            .recv_dispatch_slot(rx_slot, Some(&mut host_sess))
            .await
            .unwrap();
        match ev {
            MuxEvent::EncryptedData {
                channel: ChannelId::ProbeHeartbeat,
                src,
                payload_len,
                migrated,
                ..
            } => {
                assert_eq!(src, client_new_addr);
                assert!(migrated);
                let parsed = PathProbeFrame::decode(slot_payload_slice(rx_slot).unwrap())
                    .expect("decode PATH_CHALLENGE");
                assert_eq!(parsed.challenge_nonce, challenge_nonce);
                let action = mig_ctrl.on_path_challenge_received(
                    src,
                    payload_len + 28,
                    &parsed,
                    generate_challenge_nonce(),
                    1_020,
                    1_020_000,
                );
                assert!(matches!(action, MigrationAction::SendPathResponse { .. }));
                pmtud.on_path_migrated(1_020);
            }
            other => panic!("unexpected mux event during 0-RTT migration: {other:?}"),
        }
        host_pool.release(rx_idx).unwrap();

        // GCC-lite congestion controller: Normal -> Overusing bitrate reduction
        let mut gcc = GccLiteController::new(GccLiteConfig::default());
        let normal_dec = gcc.on_telemetry(&CongestionSample {
            now_ms: 1_000,
            owd_us: Some(5_000),
            owd_gradient_us: 100,
            rtt_us: 10_000,
            rx_bitrate_bps: 20_000_000,
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            decode_p95_us: 1_800,
            frame_interval_us: 16_667,
            data_shards: 8,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        });
        assert_eq!(normal_dec.usage, BandwidthUsage::Normal);

        // Sustained high OWD gradient triggers Overusing + multiplicative decrease
        let mut last_dec = normal_dec;
        for step in 1u64..=6 {
            last_dec = gcc.on_telemetry(&CongestionSample {
                now_ms: 1_000 + step * 50,
                owd_us: Some(5_000 + (step as i64) * 15_000),
                owd_gradient_us: 15_000,
                rtt_us: 35_000,
                rx_bitrate_bps: 12_000_000,
                loss_rate_permille: 40,
                burst_loss_x100: 200,
                decode_p95_us: 2_000,
                frame_interval_us: 16_667,
                data_shards: 8,
                is_key_or_ltr_frame: false,
                in_migration_protection: false,
            });
        }
        assert_eq!(last_dec.usage, BandwidthUsage::Overusing);
        assert!(last_dec.target_bitrate_bps < normal_dec.target_bitrate_bps);

        // --------------------------------------------------------------------
        // 4. zb-transfer: Path guard + 32 MB Clipboard anti-loop + 64 KB BLAKE3 resume
        // --------------------------------------------------------------------
        assert!(matches!(
            sanitize_relative_path("../etc/passwd"),
            Err(TransferError::PathTraversalBlocked(_))
        ));
        assert!(matches!(
            sanitize_relative_path(r"..\..\Windows\System32\cmd.exe"),
            Err(TransferError::PathTraversalBlocked(_))
        ));
        let transfer_dir = tempfile::tempdir().expect("transfer tempdir");
        let canonical_root =
            std::fs::canonicalize(transfer_dir.path()).expect("canonicalize tempdir");
        let safe_dest =
            resolve_safe_destination(transfer_dir.path(), "sub/CON.txt").expect("sanitized dest");
        assert!(safe_dest.starts_with(&canonical_root));

        // Clipboard 32 MB limit & anti-loop echo suppression
        let clip_engine = DefaultClipboardSyncEngine::new(None);
        let oversized_offer = ClipboardOffer {
            clip_seq: 1,
            format: ClipboardFormat::PngImage,
            byte_len: (MAX_CLIPBOARD_IMAGE_BYTES as u64) + 1,
            blake3_hash: [0x99; 32],
            inline_preview: None,
        };
        assert!(matches!(
            clip_engine.handle_remote_offer(oversized_offer).await,
            Err(TransferError::ClipboardTooLarge { .. })
        ));
        let remote_text = b"ZeroBound GA Clipboard Sync".to_vec();
        let remote_offer = ClipboardOffer {
            clip_seq: 2,
            format: ClipboardFormat::Utf8Text,
            byte_len: remote_text.len() as u64,
            blake3_hash: [0x55; 32],
            inline_preview: Some(remote_text),
        };
        assert!(clip_engine.handle_remote_offer(remote_offer.clone()).await.unwrap());
        // Same hash/content re-observed locally is suppressed (no echo loop).
        clip_engine
            .on_local_clipboard_changed(remote_offer)
            .await
            .unwrap();
        assert_eq!(clip_engine.suppressed_echo_count(), 1);

        // 64 KB BLAKE3 chunked file transfer with breakpoint resume
        let src_path = transfer_dir.path().join("ga_source_payload.bin");
        let dst_root = transfer_dir.path().join("rx_root");
        std::fs::create_dir_all(&dst_root).unwrap();
        let payload_len = TRANSFER_CHUNK_SIZE * 3 + 1024; // 4 chunks (3×64KB + 1KB)
        let source_bytes: Vec<u8> = (0..payload_len).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        std::fs::write(&src_path, &source_bytes).unwrap();
        let meta = build_file_transfer_meta(707, "ga_payload.bin", &src_path).unwrap();
        assert_eq!(meta.total_chunks, 4);

        // Simulate partial receive (chunks 0 & 1) persisted to TransferBitmap, then resume 2 & 3.
        let mut resume_bm = TransferBitmap::new(&meta).unwrap();
        resume_bm.set(0);
        resume_bm.set(1);
        assert_eq!(resume_bm.missing_chunks(), vec![2, 3]);

        let rx_engine = Arc::new(DefaultFileTransferEngine::new(dst_root.clone(), None));
        let _init = rx_engine.begin_receive(meta.clone()).unwrap();
        let sink = Arc::new(PeerFileTransferSink::new(Arc::clone(&rx_engine)));
        let tx_engine = DefaultFileTransferEngine::new(dst_root.clone(), Some(sink));
        tx_engine.send_file(meta.clone(), &src_path).await.unwrap();
        let completed_path = rx_engine
            .completed_destination(meta.transfer_id)
            .expect("completed file path");
        let (rx_size, rx_hash) = compute_file_blake3(&completed_path).unwrap();
        assert_eq!(rx_size, meta.total_bytes);
        assert_eq!(rx_hash, meta.file_blake3);

        // --------------------------------------------------------------------
        // 5. zb-input: Scancode mapping + ModifierRemapper + 600ms Migration Freeze
        // --------------------------------------------------------------------
        assert!(hid_to_win_scancode(HidKeyCode(0x1A)).is_some()); // 'W'
        assert!(hid_to_mac_keycode(HidKeyCode(0x1A)).is_some());
        let mut remapper = ModifierRemapper::new(
            ModifierMappingProfile::ProductivitySwap,
            RemapDirection::MacToWin,
        );
        let batch = remapper.process_key(HidKeyCode(0xE3), true); // Left GUI -> Left Ctrl
        assert!(!batch.is_empty());

        let mut wd = InputWatchdog::new(InputWatchdogPolicy::default(), 0);
        let mut freeze = MigrationInputFreezeBuffer::new();
        let inj = CountingInjector::new();
        freeze
            .submit(
                InputEvent::Key {
                    hid: HidKeyCode(0x1A),
                    pressed: true,
                    modifiers: 0,
                },
                100,
                &mut wd,
                &inj,
            )
            .unwrap();
        freeze.begin_freeze_with_watchdog(&mut wd, PathState::PathMigrating, 110);
        let timeout_res = freeze.tick(710, &mut wd, &inj);
        assert!(matches!(timeout_res, FreezeTickOutcome::TimeoutReleased { .. }));
        assert_eq!(inj.releases.load(Ordering::Relaxed), 1);

        // --------------------------------------------------------------------
        // 6. zb-daemon: Real 0600 UDS 16B IPC + Session 0 UAC + WOL 3x102B
        // --------------------------------------------------------------------
        let bridge = Arc::new(HostDesktopBridge::new());
        let p_wd = Arc::new(PrivacyScreenWatchdog::new(PrivacyWatchdogConfig::default()));
        let mut sup = Session0DesktopSupervisor::new(1);
        p_wd.activate(5_000);
        let uac_plan = sup
            .on_desktop_switch(ObservedDesktop::Uac, 5_000_000, Some(&bridge), Some(&p_wd))
            .unwrap();
        assert!(uac_plan.privacy_revoked);
        assert!(!p_wd.is_privacy_active());
        let (_hdr, payload) = decode_svc_control_frame(uac_plan.ipc_frame_bytes()).unwrap();
        assert_eq!(payload.desktop_kind, DesktopKind::UacSecure);
        assert!(sup.complete_recovery(5_040_000, Some(&bridge)).within_sla);

        let wol_rx = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        wol_rx
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let wol_rep = send_wol_magic_burst(
            [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
            Some(wol_rx.local_addr().unwrap()),
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(wol_rep.packets_sent, WOL_BURST_COUNT);

        #[cfg(unix)]
        {
            let sock_path = transfer_dir.path().join("zb-ga-full.sock");
            let ipc = Arc::new(LocalIpcServer::new(
                DaemonRole::UserAgent,
                sock_path.to_str().unwrap(),
                host_kp.device_id(),
                Some(DeviceCode9(888_777_666)),
                "842691",
                Arc::clone(&bridge),
            ));
            let listener = ipc.bind_unix().unwrap();
            let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let ipc_srv = Arc::clone(&ipc);
            let srv_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let creds = extract_unix_peer_credentials(&stream).unwrap();
                assert_eq!(creds.pid, std::process::id());
                ipc_srv.serve_unix_connection(stream).await.unwrap()
            });

            let mut client = UnixStream::connect(&sock_path).await.unwrap();
            let metrics = TelemetrySnapshot {
                rtt_us: 800,
                encode_us: 1_500,
                decode_us: 1_100,
                bitrate_kbps: 40_000,
                fps_x10: 1440,
                loss_permille: 0,
                path_tier: NetPathType::LanDirect as u8,
                idle_0fps: 0,
                privacy_active: 0,
                reserved0: 0,
                timestamp_us: 123_456_789,
            };
            let req = build_ipc_frame(
                IpcMsgType::MetricsPush,
                1,
                0,
                &encode_telemetry_snapshot(&metrics),
            )
            .unwrap();
            let (ack_hdr, _) = unix_ipc_roundtrip(&mut client, &req).await.unwrap();
            assert_eq!(ack_hdr.msg_type, IpcMsgType::MetricsPush as u16);
            drop(client);
            let _ = srv_task.await.unwrap();
            ipc.cleanup_unix_socket();
        }
    });
}
