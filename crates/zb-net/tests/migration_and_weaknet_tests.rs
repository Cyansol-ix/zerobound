use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use zb_crypto::{CipherSuite, ZbAeadCipher};
use zb_net::{
    AdaptiveFecCodec, BandwidthUsage, BottleneckKind, CandidateKind, CgnatKeepaliveStateMachine,
    CongestionController, CongestionSample, DplpmtudStateMachine, DscpClass,
    FullWaterfallConnector, GCC_HIGH_RTT_LTR_THRESHOLD_US, GccLiteConfig, GccLiteController,
    HybridFecCodec, MIGRATION_ANTI_AMPLIFICATION_FACTOR, MIGRATION_PROTECTION_WINDOW_MS,
    MicrosecondPacer, MigrationAction, MigrationController, MuxCryptoSession, MuxError, MuxEvent,
    NatBehaviorType, NetCandidate, NetError, PATH_PROBE_ENCRYPTED_WIRE_BYTES, PMTUD_BASE_MTU,
    PMTUD_MAX_MTU, PUNCH_FLAG_IS_HOST_SENDER, PUNCH_MSG_ACK, PUNCH_MSG_PROBE,
    PUNCH_MSG_RELAY_UPGRADE, PUNCH_TIER_STUN_CONE, PathProbeFrame, PathProbeKind,
    PeerCandidateBundle, PmtudState, RELAY_UDP_BIND_MAGIC, RELAY_UDP_CTRL_ACK_BYTES,
    RELAY_UDP_CTRL_FRAME_BYTES, RELAY_UDP_RELEASE_ACK_MAGIC, RELAY_UDP_RELEASE_MAGIC,
    RelayReleaseBinding, RelayUpgradeScheduler, SIGNAL_FRAME_MAGIC, SIGNAL_FRAME_VERSION,
    SinglePortMux, StandbySignalClient, WS_OP_ERR, build_signed_punch_probe,
    decode_release_relay_frame, encode_ack_frame, execute_active_zero_rtt_migration,
    generate_challenge_nonce, send_path_probe_frame, verify_incoming_punch_probe,
};
use zb_proto::wire::{SLOT_OUTER_HEADER_OFFSET, slot_payload_slice, write_punch_probe};
use zb_proto::{
    ArenaSlabPool, CGNAT_KEEPALIVE_INTERVAL_SEC, ChannelId, DeviceId, NetPathType,
    PACKET_HEADROOM_BYTES, PathProfile, PathState, PunchProbePacket,
    RELAY_SILENT_UPGRADE_INTERVAL_SEC, SIGNAL_HEARTBEAT_INTERVAL_SEC,
};

// ============================================================================
// Counting Global Allocator for Zero-Heap-Allocation Hot-Path Assertions
// ============================================================================

struct CountingAllocator;

thread_local! {
    static THREAD_COUNTING: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` while incrementing a const-initialized
// thread-local counter so concurrent test threads never cross-contaminate zero-alloc assertions.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = THREAD_COUNTING.try_with(|flag| {
            if flag.get() {
                let _ = THREAD_ALLOCS.try_with(|cnt| cnt.set(cnt.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarding unchanged `layout` to the global `System` allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarding unchanged `(ptr, layout)` to the global `System` allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAllocator = CountingAllocator;

fn count_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    THREAD_ALLOCS.with(|cnt| cnt.set(0));
    THREAD_COUNTING.with(|flag| flag.set(true));
    let result = f();
    THREAD_COUNTING.with(|flag| flag.set(false));
    let count = THREAD_ALLOCS.with(Cell::get);
    (result, count)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_millis() as u64
}

fn build_crypto_pair(
    session_id: u32,
    host_peer_addr: SocketAddr,
    client_peer_addr: SocketAddr,
) -> (MuxCryptoSession, MuxCryptoSession) {
    let key_h2c = [0x31u8; 32];
    let key_c2h = [0x62u8; 32];
    let host = MuxCryptoSession::new(
        session_id,
        true,
        1,
        ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &key_h2c).expect("host tx cipher"),
        ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &key_c2h).expect("host rx cipher"),
        host_peer_addr,
    )
    .with_auto_migrate(false);
    let client = MuxCryptoSession::new(
        session_id,
        false,
        1,
        ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &key_c2h).expect("client tx cipher"),
        ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &key_h2c).expect("client rx cipher"),
        client_peer_addr,
    )
    .with_auto_migrate(false);
    (host, client)
}

/// Deterministic xorshift64* PRNG for repeatable weak-network packet loss simulations.
struct DeterministicRng(u64);

impl DeterministicRng {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }
}

// ============================================================================
// NAT-T09: Wi-Fi <-> 5G 0-RTT Migration (<= 50 ms) & Anti-Spoofing Guard
// ============================================================================

#[tokio::test]
async fn nat_t09_wifi_to_5g_zero_rtt_migration_and_anti_spoofing() {
    let session_id = 0x7788_99AAu32;

    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Cs4,
    )
    .expect("bind host mux");
    let mut client_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Ef,
    )
    .expect("bind client wifi mux");
    let attacker_sock = UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind attacker sock");

    let host_addr = host_mux.local_addr();
    let wifi_client_addr = client_mux.local_addr();

    let (mut host_sess, mut client_sess) =
        build_crypto_pair(session_id, wifi_client_addr, host_addr);
    let mut host_mig = MigrationController::new(session_id, NetPathType::LanDirect, wifi_client_addr);
    let mut client_mig = MigrationController::new(session_id, NetPathType::LanDirect, host_addr);

    // Promote PMTUD on both sides to 1400 B prior to migration so we verify reset -> 1200 B.
    let mut host_pmtud = DplpmtudStateMachine::new(0).with_timings(10, 5, 50);
    let mut client_pmtud = DplpmtudStateMachine::new(0).with_timings(10, 5, 50);
    for pmtud in [&mut host_pmtud, &mut client_pmtud] {
        let mut t = 20u64;
        for _ in 0..6 {
            let req = pmtud.poll_probe(t).expect("pmtud probe");
            pmtud.on_probe_ack(req.probe_seq, req.probe_size, t + 1);
            t += 10;
        }
        assert_eq!(pmtud.state(), PmtudState::Active1400);
        assert_eq!(pmtud.active_mtu(), PMTUD_MAX_MTU);
    }

    let mut host_pool = ArenaSlabPool::new();
    let mut client_pool = ArenaSlabPool::new();

    // 1. Live Wi-Fi traffic (video + input) flows cleanly before switch.
    client_mux
        .send_encrypted_from_pool(
            &mut client_pool,
            &mut client_sess,
            ChannelId::RealtimeInput,
            true,
            host_addr,
            |dst| {
                let msg = b"wifi-input-before-roam";
                dst[..msg.len()].copy_from_slice(msg);
                Ok(msg.len())
            },
        )
        .await
        .expect("send wifi input");

    let rx_idx = host_pool.acquire().expect("acquire host slot");
    let captured_wifi_wire: Vec<u8> = {
        let slot = host_pool.slot_mut(rx_idx).expect("slot mut");
        let (wire_len, src) = host_mux
            .socket()
            .recv_from(&mut slot.buf[SLOT_OUTER_HEADER_OFFSET..])
            .await
            .expect("host recv wifi");
        let raw_copy = slot.buf[SLOT_OUTER_HEADER_OFFSET..SLOT_OUTER_HEADER_OFFSET + wire_len]
            .to_vec();
        let ev = host_mux
            .dispatch_inbound_slot(slot, wire_len, src, Some(&mut host_sess))
            .expect("valid wifi packet");
        assert!(matches!(
            ev,
            MuxEvent::EncryptedData {
                channel: ChannelId::RealtimeInput,
                migrated: false,
                ..
            }
        ));
        raw_copy
    };
    host_pool.release(rx_idx).expect("release host slot");

    let highest_before_attack = host_sess.anti_replay().highest_seq();

    // 2. ANTI-SPOOFING: Attacker sends (a) forged AEAD packet and (b) replayed valid packet
    //    from a spoofed UDP source port. Neither may hijack `active_peer_addr` or pollute replay.
    let mut forged = captured_wifi_wire.clone();
    forged[8..12].copy_from_slice(&0x00FF_FFFFu32.to_le_bytes());
    forged[12] ^= 0xAA;
    attacker_sock
        .send_to(&forged, host_addr)
        .await
        .expect("send forged");
    let rx_idx = host_pool.acquire().expect("acquire");
    {
        let slot = host_pool.slot_mut(rx_idx).expect("slot");
        let err = host_mux
            .recv_dispatch_slot(slot, Some(&mut host_sess))
            .await
            .expect_err("forged spoof packet MUST fail AEAD");
        assert!(matches!(err, MuxError::Crypto(zb_crypto::CryptoError::AuthFailed)));
        assert_eq!(host_sess.active_peer_addr(), wifi_client_addr);
        assert_eq!(host_sess.anti_replay().highest_seq(), highest_before_attack);
    }

    // Replayed valid packet from attacker source address MUST also fail Anti-Replay!
    attacker_sock
        .send_to(&captured_wifi_wire, host_addr)
        .await
        .expect("send replay");
    {
        let slot = host_pool.slot_mut(rx_idx).expect("slot");
        let err = host_mux
            .recv_dispatch_slot(slot, Some(&mut host_sess))
            .await
            .expect_err("replayed packet MUST fail anti-replay");
        assert!(matches!(
            err,
            MuxError::Crypto(zb_crypto::CryptoError::ReplayRejected(_))
        ));
        assert_eq!(host_sess.active_peer_addr(), wifi_client_addr);
    }
    host_pool.release(rx_idx).expect("release");

    // 3. ANTI-AMPLIFICATION (<= 3x) & ZERO-ALLOCATION HOT-PATH CHECK on MigrationController:
    let mut amp_ctrl = MigrationController::new(session_id, NetPathType::LanDirect, wifi_client_addr);
    let spoofed_candidate = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77)), 44444);
    let (amp_action, allocs_rx) = count_allocs(|| {
        // Tiny 10-byte authenticated packet => 3x budget is only 30 bytes (< 52B PATH_CHALLENGE).
        amp_ctrl.on_authenticated_rx(
            spoofed_candidate,
            10,
            NetPathType::WanStunConeP2p,
            [1, 2, 3, 4, 5, 6, 7, 8],
            1_000,
            1_000_000,
        )
    });
    assert_eq!(allocs_rx, 0, "MigrationController hot path must be zero-alloc");
    assert_eq!(
        amp_action,
        MigrationAction::AmplificationLimited {
            target: spoofed_candidate
        }
    );
    assert!(amp_ctrl.amplification_blocks() >= 1);

    // Once 40 bytes received (3x = 120B >= 52B), sending one PATH_CHALLENGE is permitted,
    // while exceeding 3x (e.g., trying to send 100 more bytes) is strictly blocked!
    let act2 = amp_ctrl.on_authenticated_rx(
        spoofed_candidate,
        30,
        NetPathType::WanStunConeP2p,
        [1, 2, 3, 4, 5, 6, 7, 8],
        1_010,
        1_010_000,
    );
    assert!(matches!(act2, MigrationAction::SendPathChallenge { .. }));
    assert_eq!(MIGRATION_ANTI_AMPLIFICATION_FACTOR, 3);
    assert!(matches!(
        amp_ctrl.record_outbound_bytes(spoofed_candidate, 100),
        Err(NetError::MigrationRejected(_))
    ));
    // Wrong nonce PATH_RESPONSE MUST be rejected without mutating active peer!
    let bad_resp = PathProbeFrame::new_response(
        NetPathType::WanStunConeP2p,
        0,
        [9, 9, 9, 9, 9, 9, 9, 9],
        1_010_000,
    );
    assert!(matches!(
        amp_ctrl.on_path_response_received(
            spoofed_candidate,
            &bad_resp,
            1_020,
            1_020_000,
            &mut host_sess,
            &mut host_pmtud,
        ),
        Err(NetError::MigrationRejected(_))
    ));
    assert_eq!(host_sess.active_peer_addr(), wifi_client_addr);
    assert_eq!(host_pmtud.active_mtu(), PMTUD_MAX_MTU);

    // 4. REAL UDP Wi-Fi -> 5G 0-RTT MIGRATION (<= 50 ms recovery SLA):
    let host_task = tokio::spawn(async move {
        let mut pool = host_pool;
        let rx_idx = pool.acquire().expect("host slot");
        let mut host_completed = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let slot = pool.slot_mut(rx_idx).expect("slot");
            match tokio::time::timeout_at(
                deadline,
                host_mux.recv_dispatch_slot(slot, Some(&mut host_sess)),
            )
            .await
            {
                Ok(Ok(MuxEvent::EncryptedData {
                    channel: ChannelId::ProbeHeartbeat,
                    payload_len,
                    src,
                    ..
                })) => {
                    let wire_len = slot.total_wire_len as usize;
                    let frame = PathProbeFrame::decode(
                        &slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + payload_len],
                    )
                    .expect("valid PathProbeFrame");
                    let now_ms = unix_now_ms();
                    let now_us = now_ms.saturating_mul(1000);
                    match frame.kind {
                        PathProbeKind::PathChallenge => {
                            let action = host_mig.on_path_challenge_received(
                                src,
                                wire_len,
                                &frame,
                                generate_challenge_nonce(),
                                now_ms,
                                now_us,
                            );
                            if let MigrationAction::SendPathResponse {
                                target,
                                response,
                                follow_up_challenge,
                            } = action
                            {
                                send_path_probe_frame(
                                    &host_mux,
                                    &mut pool,
                                    &mut host_sess,
                                    &response,
                                    target,
                                )
                                .await
                                .expect("host send path response");
                                if let Some(ch) = follow_up_challenge {
                                    send_path_probe_frame(
                                        &host_mux,
                                        &mut pool,
                                        &mut host_sess,
                                        &ch,
                                        target,
                                    )
                                    .await
                                    .expect("host send reverse challenge");
                                }
                            }
                        }
                        PathProbeKind::PathResponse => {
                            let done = host_mig
                                .on_path_response_received(
                                    src,
                                    &frame,
                                    now_ms,
                                    now_us,
                                    &mut host_sess,
                                    &mut host_pmtud,
                                )
                                .expect("host complete migration");
                            host_completed = Some(done);
                            break;
                        }
                        _ => {}
                    }
                }
                _ => break,
            }
        }
        pool.release(rx_idx).expect("release");

        // After migration completes, verify live bidirectional encrypted video + input!
        let peer_target = host_sess.active_peer_addr();
        host_mux
            .send_encrypted_from_pool(
                &mut pool,
                &mut host_sess,
                ChannelId::VideoStream,
                false,
                peer_target,
                |dst| {
                    let frame = b"post-5g-migration-video-slice-0";
                    dst[..frame.len()].copy_from_slice(frame);
                    Ok(frame.len())
                },
            )
            .await
            .expect("host send post-migration video");

        let rx_idx2 = pool.acquire().expect("rx2");
        let post_input_ok = {
            let slot = pool.slot_mut(rx_idx2).expect("slot2");
            let ev = tokio::time::timeout(
                Duration::from_secs(1),
                host_mux.recv_dispatch_slot(slot, Some(&mut host_sess)),
            )
            .await
            .expect("post-mig input timeout")
            .expect("post-mig input ok");
            matches!(
                ev,
                MuxEvent::EncryptedData {
                    channel: ChannelId::RealtimeInput,
                    migrated: false,
                    ..
                }
            ) && slot_payload_slice(slot).expect("payload") == b"5g-input-zero-interruption"
        };
        pool.release(rx_idx2).expect("release rx2");

        (host_completed, host_sess.active_peer_addr(), host_pmtud.active_mtu(), host_mig, post_input_ok)
    });

    // Client suddenly switches interface: binds brand-new 5G local UDP socket.
    let new_5g_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Ef,
    )
    .expect("bind new 5g mux");
    let new_5g_addr = new_5g_mux.local_addr();
    assert_ne!(new_5g_addr, wifi_client_addr);

    let mig_now_ms = unix_now_ms();
    let t0 = Instant::now();
    let client_done = execute_active_zero_rtt_migration(
        &mut client_mux,
        new_5g_mux,
        &mut client_pool,
        &mut client_sess,
        &mut client_mig,
        &mut client_pmtud,
        host_addr,
        NetPathType::WanStunConeP2p,
        false,
        None,
        mig_now_ms,
        500,
    )
    .await
    .expect("client 0-RTT migration succeeded");
    let recovery_ms = t0.elapsed().as_millis();

    assert!(
        recovery_ms <= 50,
        "Wi-Fi -> 5G 0-RTT migration recovery took {recovery_ms} ms (> 50 ms SLA)"
    );
    assert!(client_done.event.is_zero_rtt_migration);
    assert_eq!(client_done.event.session_id, session_id);
    assert_eq!(client_done.event.old_path, NetPathType::LanDirect);
    assert_eq!(client_done.event.new_path, NetPathType::WanStunConeP2p);
    assert_eq!(client_mux.local_addr(), new_5g_addr);
    assert_eq!(client_pmtud.active_mtu(), PMTUD_BASE_MTU);
    assert_eq!(client_done.pmtud_reset_mtu, PMTUD_BASE_MTU);
    assert!(client_mig.is_in_protection_window(mig_now_ms + 100));
    assert!(client_mig.is_in_protection_window(mig_now_ms + MIGRATION_PROTECTION_WINDOW_MS - 1));
    assert!(!client_mig.is_in_protection_window(mig_now_ms + MIGRATION_PROTECTION_WINDOW_MS + 50));
    assert!(client_done.protection_signal.active);
    assert!(client_done.protection_signal.reset_owd_baseline);
    assert!(client_done.protection_signal.request_ltr_anchor);

    // Receive Host's post-migration video frame on the atomically swapped 5G socket!
    let c_rx = client_pool.acquire().expect("client rx slot");
    {
        let slot = client_pool.slot_mut(c_rx).expect("slot");
        let ev = tokio::time::timeout(
            Duration::from_secs(1),
            client_mux.recv_dispatch_slot(slot, Some(&mut client_sess)),
        )
        .await
        .expect("client post-mig video timeout")
        .expect("client post-mig video ok");
        assert!(matches!(
            ev,
            MuxEvent::EncryptedData {
                channel: ChannelId::VideoStream,
                migrated: false,
                ..
            }
        ));
        assert_eq!(
            slot_payload_slice(slot).expect("slice"),
            b"post-5g-migration-video-slice-0"
        );
    }
    client_pool.release(c_rx).expect("release client rx");

    // Send post-migration input frame over the swapped 5G socket.
    client_mux
        .send_encrypted_from_pool(
            &mut client_pool,
            &mut client_sess,
            ChannelId::RealtimeInput,
            true,
            host_addr,
            |dst| {
                let msg = b"5g-input-zero-interruption";
                dst[..msg.len()].copy_from_slice(msg);
                Ok(msg.len())
            },
        )
        .await
        .expect("client send post-mig input");

    let (host_done, host_new_peer, host_mtu, host_mig_final, post_input_ok) =
        host_task.await.expect("host task join");
    let host_done = host_done.expect("host completed bidirectional migration");
    assert!(host_done.event.is_zero_rtt_migration);
    assert_eq!(host_new_peer, new_5g_addr);
    assert_eq!(host_mtu, PMTUD_BASE_MTU);
    assert_eq!(host_mig_final.migrations_completed(), 1);
    assert_eq!(host_mig_final.path_state(), PathState::Active);
    assert!(post_input_ok);
}

// ============================================================================
// NAT-T10: Tier 5 Relay -> Background 30s Silent Upgrade Back to Direct P2P
//          + Relay Binding Reclamation & Zero Control-State Loss
// ============================================================================

#[tokio::test]
async fn nat_t10_relay_to_p2p_silent_upgrade_and_signal_binding_release() {
    let session_id = 0xAA55_1234u32;
    let punch_key = [0x4Eu8; 32];
    let session_token = 0x9988_7766u32;
    let bind_token_client = [0x7Bu8; 16];

    // 1. Spawn a local zero-decrypt UDP micro-relay honoring `ZBRB` bind & `ZBRU` release.
    let relay_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind relay"));
    let relay_addr = relay_sock.local_addr().expect("relay addr");
    let relay_active = Arc::new(AtomicBool::new(true));
    let relay_forwarded_pkts = Arc::new(AtomicUsize::new(0));
    let relay_dropped_after_release = Arc::new(AtomicUsize::new(0));
    let relay_zbru_sender: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let relay_peer_a: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let relay_peer_b: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

    let relay_task = {
        let sock = Arc::clone(&relay_sock);
        let active = Arc::clone(&relay_active);
        let fwd = Arc::clone(&relay_forwarded_pkts);
        let dropped = Arc::clone(&relay_dropped_after_release);
        let zbru_src = Arc::clone(&relay_zbru_sender);
        let pa = Arc::clone(&relay_peer_a);
        let pb = Arc::clone(&relay_peer_b);
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut ack = [0u8; RELAY_UDP_CTRL_ACK_BYTES];
            loop {
                let Ok((n, src)) = sock.recv_from(&mut buf).await else {
                    break;
                };
                if n == RELAY_UDP_CTRL_FRAME_BYTES && &buf[0..4] == RELAY_UDP_RELEASE_MAGIC {
                    let sid = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    let role = buf[8];
                    if sid == session_id && buf[9..25] == bind_token_client {
                        *zbru_src.lock().await = Some(src);
                        active.store(false, Ordering::SeqCst);
                        ack[0..4].copy_from_slice(RELAY_UDP_RELEASE_ACK_MAGIC);
                        ack[4..8].copy_from_slice(&sid.to_le_bytes());
                        ack[8] = role;
                        let _ = sock.send_to(&ack, src).await;
                    }
                    continue;
                }
                if n == RELAY_UDP_CTRL_FRAME_BYTES && &buf[0..4] == RELAY_UDP_BIND_MAGIC {
                    continue;
                }
                if !active.load(Ordering::SeqCst) {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                // Blind verbatim ciphertext forwarding based only on endpoint binding.
                let a = *pa.lock().await;
                let b = *pb.lock().await;
                if a == Some(src) {
                    if let Some(dst) = b {
                        fwd.fetch_add(1, Ordering::Relaxed);
                        let _ = sock.send_to(&buf[..n], dst).await;
                    }
                } else if b == Some(src) {
                    if let Some(dst) = a {
                        fwd.fetch_add(1, Ordering::Relaxed);
                        let _ = sock.send_to(&buf[..n], dst).await;
                    }
                }
            }
        })
    };

    // 2. Spawn a local WebSocket signaling server mirroring `services/zb-signal/src/server.rs`
    //    binary `WS_OP_RELEASE_RELAY` authentication (`session_id`, `role`, `bind_token`).
    let ws_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ws signal");
    let ws_addr = ws_listener.local_addr().expect("ws addr");
    let ws_released_record: Arc<Mutex<Option<(u32, u8, u8)>>> = Arc::new(Mutex::new(None));
    let ws_rejected_forged_count = Arc::new(AtomicUsize::new(0));
    let ws_task = {
        let rec = Arc::clone(&ws_released_record);
        let rejected = Arc::clone(&ws_rejected_forged_count);
        tokio::spawn(async move {
            let m = SIGNAL_FRAME_MAGIC.to_le_bytes();
            let err_frame = vec![m[0], m[1], SIGNAL_FRAME_VERSION, WS_OP_ERR];
            // Handle 2 connections: (1) negative forged-token attempt, (2) authentic release.
            for _ in 0..2 {
                if let Ok((stream, _)) = ws_listener.accept().await {
                    if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                        if let Some(Ok(Message::Binary(data))) = ws.next().await {
                            match decode_release_relay_frame(&data) {
                                Ok((sid, role, tier, token))
                                    if sid == session_id
                                        && role == 0
                                        && token == bind_token_client =>
                                {
                                    *rec.lock().await = Some((sid, role, tier));
                                    let _ = ws
                                        .send(Message::Binary(encode_ack_frame().to_vec()))
                                        .await;
                                }
                                _ => {
                                    rejected.fetch_add(1, Ordering::SeqCst);
                                    let _ = ws.send(Message::Binary(err_frame.clone())).await;
                                }
                            }
                        }
                    }
                }
            }
        })
    };

    // 3. Bind Host and Client media sockets initially communicating via Tier 5 Relay.
    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Cs4,
    )
    .expect("bind host");
    let mut client_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Ef,
    )
    .expect("bind client");
    let host_direct_addr = host_mux.local_addr();
    let client_orig_relay_addr = client_mux.local_addr();
    *relay_peer_a.lock().await = Some(client_orig_relay_addr);
    *relay_peer_b.lock().await = Some(host_direct_addr);

    let (mut host_sess, mut client_sess) = build_crypto_pair(session_id, relay_addr, relay_addr);
    let mut host_mig =
        MigrationController::new(session_id, NetPathType::WanRelayFallback, relay_addr);
    let mut client_mig =
        MigrationController::new(session_id, NetPathType::WanRelayFallback, relay_addr);
    let mut host_pmtud = DplpmtudStateMachine::new(0);
    let mut client_pmtud = DplpmtudStateMachine::new(0);

    let mut host_pool = ArenaSlabPool::new();
    let mut client_pool = ArenaSlabPool::new();

    // Verify 30s scheduler trigger semantics (`RELAY_SILENT_UPGRADE_INTERVAL_SEC == 30`).
    let t_start = unix_now_ms();
    let mut scheduler = RelayUpgradeScheduler::new(t_start);
    assert_eq!(
        scheduler.upgrade_interval_secs(),
        RELAY_SILENT_UPGRADE_INTERVAL_SEC
    );
    assert!(!scheduler.should_attempt_upgrade(NetPathType::WanRelayFallback, t_start + 29_000));
    assert!(scheduler.should_attempt_upgrade(NetPathType::WanRelayFallback, t_start + 30_000));
    assert!(!scheduler.should_attempt_upgrade(NetPathType::WanStunConeP2p, t_start + 60_000));

    // Gate controlling when direct P2P packets are accepted by Host (simulating NAT3 opening up).
    let direct_path_open = Arc::new(AtomicBool::new(false));
    let host_ctrl_seqs = Arc::new(Mutex::new(Vec::<u32>::new()));

    // Spawn Host loop handling Relay media + 0x04 control + 0xF1 silent upgrade probes + 0x05 PATH_CHALLENGE.
    let host_task = {
        let open_flag = Arc::clone(&direct_path_open);
        let ctrl_seqs = Arc::clone(&host_ctrl_seqs);
        tokio::spawn(async move {
            let rx_idx = host_pool.acquire().expect("host slot");
            let mut upgraded = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            let mut tx_punch = [0u8; core::mem::size_of::<PunchProbePacket>()];

            while tokio::time::Instant::now() < deadline {
                let slot = host_pool.slot_mut(rx_idx).expect("slot");
                let res = tokio::time::timeout(
                    Duration::from_millis(500),
                    host_mux.recv_dispatch_slot(slot, Some(&mut host_sess)),
                )
                .await;
                let Ok(Ok(ev)) = res else {
                    continue;
                };
                match ev {
                    MuxEvent::PunchProbe { packet, src } => {
                        if !open_flag.load(Ordering::SeqCst) {
                            continue;
                        }
                        let mut raw = [0u8; core::mem::size_of::<PunchProbePacket>()];
                        let _ = write_punch_probe(&packet, &mut raw);
                        if verify_incoming_punch_probe(&raw, &punch_key, session_token).is_some()
                            && matches!(
                                packet.msg_kind,
                                PUNCH_MSG_PROBE | PUNCH_MSG_RELAY_UPGRADE
                            )
                        {
                            let ack = build_signed_punch_probe(
                                &punch_key,
                                PUNCH_MSG_ACK,
                                PUNCH_TIER_STUN_CONE,
                                PUNCH_FLAG_IS_HOST_SENDER,
                                packet.candidate_id,
                                packet.tx_ts_us32,
                                session_token,
                            );
                            let _ = write_punch_probe(&ack, &mut tx_punch);
                            let _ = host_mux.send_raw(&tx_punch, src).await;
                        }
                    }
                    MuxEvent::EncryptedData {
                        channel: ChannelId::ReliableControl,
                        payload_len,
                        src,
                        ..
                    } => {
                        let data = &slot.buf
                            [PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + payload_len];
                        if data.len() >= 4 {
                            let seq = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                            ctrl_seqs.lock().await.push(seq);
                            if upgraded && src != relay_addr {
                                break;
                            }
                        }
                    }
                    MuxEvent::EncryptedData {
                        channel: ChannelId::ProbeHeartbeat,
                        payload_len,
                        src,
                        ..
                    } => {
                        let wire_len = slot.total_wire_len as usize;
                        if let Some(frame) = PathProbeFrame::decode(
                            &slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + payload_len],
                        ) {
                            let now_ms = unix_now_ms();
                            let now_us = now_ms.saturating_mul(1000);
                            match frame.kind {
                                PathProbeKind::PathChallenge => {
                                    let action = host_mig.on_path_challenge_received(
                                        src,
                                        wire_len,
                                        &frame,
                                        generate_challenge_nonce(),
                                        now_ms,
                                        now_us,
                                    );
                                    if let MigrationAction::SendPathResponse {
                                        target,
                                        response,
                                        follow_up_challenge,
                                    } = action
                                    {
                                        let _ = send_path_probe_frame(
                                            &host_mux,
                                            &mut host_pool,
                                            &mut host_sess,
                                            &response,
                                            target,
                                        )
                                        .await;
                                        if let Some(ch) = follow_up_challenge {
                                            let _ = send_path_probe_frame(
                                                &host_mux,
                                                &mut host_pool,
                                                &mut host_sess,
                                                &ch,
                                                target,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                PathProbeKind::PathResponse
                                    if host_mig
                                        .on_path_response_received(
                                            src,
                                            &frame,
                                            now_ms,
                                            now_us,
                                            &mut host_sess,
                                            &mut host_pmtud,
                                        )
                                        .is_ok() =>
                                {
                                    upgraded = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            host_pool.release(rx_idx).expect("release host slot");
            (upgraded, host_sess.active_peer_addr(), host_mig.active_path_type())
        })
    };

    // 4. Send 0x04 reliable control frames 1 & 2 over active Tier 5 Relay.
    for ctrl_seq in [1u32, 2u32] {
        client_mux
            .send_encrypted_from_pool(
                &mut client_pool,
                &mut client_sess,
                ChannelId::ReliableControl,
                false,
                relay_addr,
                |dst| {
                    dst[0..4].copy_from_slice(&ctrl_seq.to_le_bytes());
                    Ok(4)
                },
            )
            .await
            .expect("send relay control");
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        relay_forwarded_pkts.load(Ordering::Relaxed) >= 2,
        "initial session traffic must flow over Tier 5 Relay"
    );

    // 5. While direct path is still blocked, silent upgrade returns None without interrupting Relay!
    let bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x10; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 1,
            kind: CandidateKind::ServerReflexive,
            addr: host_direct_addr,
            priority: 100,
        }],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: Some(relay_addr),
    };
    let connector = FullWaterfallConnector::new(false, NatBehaviorType::PortRestrictedNat3)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .with_timeouts(20, 180);

    let failed_upgrade = scheduler
        .attempt_verified_silent_upgrade(
            &connector,
            &mut client_mux,
            &mut client_pool,
            &mut client_sess,
            &mut client_mig,
            &mut client_pmtud,
            &bundle,
            None,
            None,
            t_start + 30_000,
            200,
        )
        .await;
    assert!(
        failed_upgrade.is_none(),
        "blocked direct path must keep Relay uninterrupted"
    );
    assert_eq!(client_sess.active_peer_addr(), relay_addr);

    // Control frame 3 still flows over Relay after failed background attempt!
    client_mux
        .send_encrypted_from_pool(
            &mut client_pool,
            &mut client_sess,
            ChannelId::ReliableControl,
            false,
            relay_addr,
            |dst| {
                dst[0..4].copy_from_slice(&3u32.to_le_bytes());
                Ok(4)
            },
        )
        .await
        .expect("send relay control #3");

    // 6. Negative auth check: forged bind_token on WS_OP_RELEASE_RELAY MUST be rejected and
    //    must NOT release the active Relay binding.
    let signal_client = StandbySignalClient::new(format!("ws://{ws_addr}/ws"));
    let mut forged_token = bind_token_client;
    forged_token[0] ^= 0xFF;
    assert!(
        signal_client
            .notify_relay_released(
                session_id,
                0,
                NetPathType::WanStunConeP2p as u8,
                &forged_token,
            )
            .await
            .is_err(),
        "forged bind_token on WS_OP_RELEASE_RELAY MUST be rejected"
    );
    assert_eq!(ws_rejected_forged_count.load(Ordering::SeqCst), 1);
    assert!(relay_active.load(Ordering::SeqCst));

    // 7. Now direct path opens + network switch triggers immediate silent upgrade back to P2P!
    direct_path_open.store(true, Ordering::SeqCst);
    scheduler.on_network_change();
    assert!(scheduler.should_attempt_upgrade(NetPathType::WanRelayFallback, t_start + 31_000));

    let relay_binding = RelayReleaseBinding {
        relay_addr,
        session_id,
        role: 0,
        bind_token: bind_token_client,
    };

    let upgraded = scheduler
        .attempt_verified_silent_upgrade(
            &connector,
            &mut client_mux,
            &mut client_pool,
            &mut client_sess,
            &mut client_mig,
            &mut client_pmtud,
            &bundle,
            Some(&relay_binding),
            Some(&signal_client),
            t_start + 31_000,
            500,
        )
        .await
        .expect("background silent upgrade to direct P2P must succeed");

    assert_eq!(upgraded.migration.event.old_path, NetPathType::WanRelayFallback);
    assert_eq!(upgraded.migration.event.new_path, NetPathType::WanStunConeP2p);
    assert!(upgraded.migration.event.is_zero_rtt_migration);
    assert_eq!(upgraded.migration.event.peer_addr, host_direct_addr);
    assert_eq!(client_sess.active_peer_addr(), host_direct_addr);
    assert!(upgraded.udp_release_sent);
    assert!(upgraded.signal_release_notified);
    assert_eq!(scheduler.upgrades_succeeded(), 1);

    // Control frame 4 flows directly over P2P (bypassing Relay!) with unbroken control state.
    let direct_target = client_sess.active_peer_addr();
    client_mux
        .send_encrypted_from_pool(
            &mut client_pool,
            &mut client_sess,
            ChannelId::ReliableControl,
            false,
            direct_target,
            |dst| {
                dst[0..4].copy_from_slice(&4u32.to_le_bytes());
                Ok(4)
            },
        )
        .await
        .expect("send direct P2P control #4");

    // Verify Relay binding was reclaimed immediately via the ORIGINAL Relay socket (same address
    // family as the Relay binding, preventing EAFNOSUPPORT on IPv4 Relay -> IPv6 P2P upgrades)
    // and drops any stale traffic.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !relay_active.load(Ordering::SeqCst),
        "UDP ZBRU release must reclaim Relay binding immediately"
    );
    assert_eq!(
        *relay_zbru_sender.lock().await,
        Some(client_orig_relay_addr),
        "ZBRU must be transmitted over the retained original Relay socket before drop"
    );
    let _ = client_mux.send_raw(&[0x01; 40], relay_addr).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(relay_dropped_after_release.load(Ordering::Relaxed) >= 1);

    let (host_upgraded, host_peer_after, host_path_after) =
        host_task.await.expect("host task join");
    assert!(host_upgraded);
    assert_eq!(host_peer_after, client_mux.local_addr());
    assert_eq!(host_path_after, NetPathType::WanStunConeP2p);

    let recorded_seqs = host_ctrl_seqs.lock().await.clone();
    assert_eq!(
        recorded_seqs,
        vec![1, 2, 3, 4],
        "reliable 0x04 control state must be 100% continuous across Relay -> P2P upgrade"
    );

    ws_task.await.expect("ws task join");
    assert_eq!(
        *ws_released_record.lock().await,
        Some((session_id, 0, NetPathType::WanStunConeP2p as u8))
    );

    relay_task.abort();
}

// ============================================================================
// NAT-T09b: Forced CGNAT Mapping Expiration -> < 300 ms 0-RTT Re-Probe Recovery
// ============================================================================

#[tokio::test]
async fn nat_t09b_cgnat_forced_expiry_reprobe_recovers_under_300ms() {
    let sid = 0x5151_A2A2u32;
    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Cs4,
    )
    .expect("bind host");
    let mut client_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Ef,
    )
    .expect("bind client");
    let host_addr = host_mux.local_addr();
    let old_client_addr = client_mux.local_addr();

    let (mut host_sess, mut client_sess) = build_crypto_pair(sid, old_client_addr, host_addr);
    let mut host_mig = MigrationController::new(sid, NetPathType::WanStunConeP2p, old_client_addr);
    let mut client_mig = MigrationController::new(sid, NetPathType::WanStunConeP2p, host_addr);
    let mut host_pmtud = DplpmtudStateMachine::new(0);
    let mut client_pmtud = DplpmtudStateMachine::new(0);
    let mut host_pool = ArenaSlabPool::new();
    let mut client_pool = ArenaSlabPool::new();

    // Simulate CGNAT forced mapping timeout: 3 consecutive missed 15s keepalives -> stale!
    let wan_profile = PathProfile::default();
    let mut ka = CgnatKeepaliveStateMachine::new(0);
    let _ = ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 15_000, 15_000_000);
    let _ = ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 30_000, 30_000_000);
    let _ = ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 45_000, 45_000_000);
    let _ = ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 60_000, 60_000_000);
    assert!(ka.is_mapping_stale(), "forced CGNAT expiry must trigger stale state");

    let host_task = tokio::spawn(async move {
        let rx_idx = host_pool.acquire().expect("host slot");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut migrated_ok = false;
        while tokio::time::Instant::now() < deadline {
            let slot = host_pool.slot_mut(rx_idx).expect("slot");
            if let Ok(Ok(MuxEvent::EncryptedData {
                channel: ChannelId::ProbeHeartbeat,
                payload_len,
                src,
                ..
            })) = tokio::time::timeout_at(
                deadline,
                host_mux.recv_dispatch_slot(slot, Some(&mut host_sess)),
            )
            .await
            {
                let wire_len = slot.total_wire_len as usize;
                if let Some(frame) = PathProbeFrame::decode(
                    &slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + payload_len],
                ) {
                    let now_ms = unix_now_ms();
                    let now_us = now_ms.saturating_mul(1000);
                    match frame.kind {
                        PathProbeKind::PathChallenge => {
                            if let MigrationAction::SendPathResponse {
                                target,
                                response,
                                follow_up_challenge,
                            } = host_mig.on_path_challenge_received(
                                src,
                                wire_len,
                                &frame,
                                generate_challenge_nonce(),
                                now_ms,
                                now_us,
                            ) {
                                let _ = send_path_probe_frame(
                                    &host_mux,
                                    &mut host_pool,
                                    &mut host_sess,
                                    &response,
                                    target,
                                )
                                .await;
                                if let Some(ch) = follow_up_challenge {
                                    let _ = send_path_probe_frame(
                                        &host_mux,
                                        &mut host_pool,
                                        &mut host_sess,
                                        &ch,
                                        target,
                                    )
                                    .await;
                                }
                            }
                        }
                        PathProbeKind::PathResponse
                            if host_mig
                                .on_path_response_received(
                                    src,
                                    &frame,
                                    now_ms,
                                    now_us,
                                    &mut host_sess,
                                    &mut host_pmtud,
                                )
                                .is_ok() =>
                        {
                            migrated_ok = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        host_pool.release(rx_idx).expect("release");
        (migrated_ok, host_sess.active_peer_addr())
    });

    // Client detects stale NAT mapping -> binds fresh ephemeral NAT port -> 0-RTT re-probe < 300 ms!
    let fresh_nat_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Ef,
    )
    .expect("bind fresh nat mux");
    let fresh_nat_addr = fresh_nat_mux.local_addr();
    let t0 = Instant::now();
    let done = execute_active_zero_rtt_migration(
        &mut client_mux,
        fresh_nat_mux,
        &mut client_pool,
        &mut client_sess,
        &mut client_mig,
        &mut client_pmtud,
        host_addr,
        NetPathType::WanStunConeP2p,
        false,
        None,
        unix_now_ms(),
        300,
    )
    .await
    .expect("CGNAT expiry 0-RTT re-probe must succeed");
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(
        elapsed_ms < 300,
        "CGNAT forced-expiry re-probe recovery took {elapsed_ms} ms (>= 300 ms SLA)"
    );
    assert!(done.event.is_zero_rtt_migration);

    let (host_ok, host_peer) = host_task.await.expect("host join");
    assert!(host_ok);
    assert_eq!(host_peer, fresh_nat_addr);
}

// ============================================================================
// P1~P6 Weak-Network & Harsh-Network Simulation Matrix
// ============================================================================

/// Helper that encodes `K` video shards + `M` parity shards via `HybridFecCodec`, drops shards
/// selected by `dropped_indices`, and returns `true` iff all missing data shards are bit-exact
/// reconstructed.
fn simulate_fec_frame_recovery(
    codec: &mut HybridFecCodec,
    k: usize,
    m: usize,
    shard_len: usize,
    seed: u64,
    drop_mask: &[bool],
) -> bool {
    let mut data: Vec<Vec<u8>> = (0..k)
        .map(|s| {
            (0..shard_len)
                .map(|b| ((seed as usize).wrapping_mul(31) ^ (s * 17) ^ b) as u8)
                .collect()
        })
        .collect();
    let mut parity: Vec<Vec<u8>> = vec![vec![0u8; shard_len]; m];

    let data_refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    let mut parity_muts: Vec<&mut [u8]> = parity.iter_mut().map(Vec::as_mut_slice).collect();
    if codec.encode_parity(&data_refs, &mut parity_muts).is_err() {
        return false;
    }

    let original = data.clone();
    let mut rx_slots: Vec<Vec<u8>> = Vec::with_capacity(k + m);
    rx_slots.append(&mut data);
    rx_slots.append(&mut parity);

    let mut present = vec![true; k + m];
    let mut missing_data_cnt = 0usize;
    for (idx, &dropped) in drop_mask.iter().enumerate().take(k + m) {
        if dropped {
            present[idx] = false;
            rx_slots[idx].fill(0);
            if idx < k {
                missing_data_cnt += 1;
            }
        }
    }
    if missing_data_cnt == 0 {
        return true;
    }

    let mut rx_muts: Vec<&mut [u8]> = rx_slots.iter_mut().map(Vec::as_mut_slice).collect();
    let Ok(recovered) = codec.recover_with_present(&mut rx_muts, &present, k) else {
        return false;
    };
    if recovered != missing_data_cnt {
        return false;
    }
    (0..k).all(|i| rx_slots[i] == original[i])
}

#[test]
fn p1_wired_lan_low_jitter() {
    let profile = PathProfile::Lan { fec_ratio_pct: 5 };
    let mut gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 60_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 120_000_000,
        profile,
        is_wired_lan: true,
        base_fps_cap: 144,
    });
    let mut pacer = MicrosecondPacer::new(60_000_000);
    let mut keepalive = CgnatKeepaliveStateMachine::new(0);

    // 40 cycles (2 seconds) of clean wired LAN: 0.5ms RTT, < 80us jitter, 0% loss.
    let mut last = gcc.last_decision();
    for i in 0..40u64 {
        let now_ms = i * 50;
        let sample = CongestionSample {
            now_ms,
            owd_us: Some(450 + ((i % 3) as i64) * 20),
            owd_gradient_us: 15,
            rtt_us: 500,
            rx_bitrate_bps: 80_000_000,
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            decode_p95_us: 1_500,
            frame_interval_us: 6_944,
            data_shards: 12,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        let (decision, allocs) = count_allocs(|| gcc.on_telemetry(&sample));
        assert_eq!(allocs, 0, "GccLiteController::on_telemetry must be zero-alloc");
        gcc.apply_to_pacer(&mut pacer);
        last = decision;
    }

    assert_eq!(last.usage, BandwidthUsage::Normal);
    assert_eq!(last.bottleneck, BottleneckKind::Healthy);
    assert!(last.target_bitrate_bps >= 60_000_000);
    assert!(last.fec_parity_ratio <= 0.05 + 1e-6);
    assert!(!last.use_ltr_refresh);
    assert!(pacer.estimated_bps() >= last.target_bitrate_bps);

    // Urgent 0x03 input packet bypasses video pacing queue with 0 delay!
    let _v1 = pacer.schedule_packet(ChannelId::VideoStream, 1200, 10_000);
    let v2 = pacer.schedule_packet(ChannelId::VideoStream, 1200, 10_000);
    let input_ts = pacer.schedule_packet(ChannelId::RealtimeInput, 108, 10_000);
    assert!(v2 > 10_000);
    assert_eq!(input_ts, 10_000, "0x03 input must bypass video pacer with zero queue");

    // LAN must NEVER emit CGNAT keepalives even after 60s silence.
    assert!(
        keepalive
            .poll_keepalive(true, profile, NetPathType::LanDirect, 60_000, 60_000_000)
            .is_none()
    );
}

#[test]
fn p2_wifi6_mild_jitter() {
    let profile = PathProfile::Lan { fec_ratio_pct: 6 };
    let mut gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 40_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 100_000_000,
        profile,
        is_wired_lan: false,
        base_fps_cap: 144,
    });
    let mut fec = HybridFecCodec::new();
    let mut rng = DeterministicRng::new(0xBEEF_0002);

    let mut min_seen_bps = u64::MAX;
    let mut last = gcc.last_decision();
    for i in 0..60u64 {
        // Wi-Fi 6 mild oscillation between 1.2ms and 3.0ms OWD (mean flat, zero queue buildup).
        let jitter_us = ((rng.next_u64() % 1_800) as i64) - 900;
        let sample = CongestionSample {
            now_ms: i * 50,
            owd_us: Some(2_100 + jitter_us),
            owd_gradient_us: (jitter_us / 4) as i32,
            rtt_us: 2_500,
            rx_bitrate_bps: 45_000_000,
            loss_rate_permille: 5, // 0.5% mild wireless loss
            burst_loss_x100: 110,
            decode_p95_us: 1_800,
            frame_interval_us: 6_944,
            data_shards: 10,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        last = gcc.on_telemetry(&sample);
        min_seen_bps = min_seen_bps.min(last.target_bitrate_bps);
    }

    assert_eq!(last.usage, BandwidthUsage::Normal);
    assert!(
        min_seen_bps >= 32_000_000,
        "Wi-Fi 6 mild jitter must not falsely collapse bitrate (min={min_seen_bps})"
    );
    assert!(
        (0.06..=0.14).contains(&last.fec_parity_ratio),
        "Wi-Fi 6 FEC ratio should stay moderate (got {:.3})",
        last.fec_parity_ratio
    );

    // 100% recovery of single-packet losses across 50 frames using chosen FEC parity.
    let m = last.fec_decision.parity_shards.max(1);
    for frame in 0..50u64 {
        let mut drops = vec![false; 10 + m];
        drops[(frame as usize) % 10] = true;
        assert!(simulate_fec_frame_recovery(&mut fec, 10, m, 1148, frame, &drops));
    }
}

#[test]
fn p3_wan_5pct_random_loss_distinguishes_from_congestion() {
    let profile = PathProfile::default(); // WanP2p
    let mut gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 25_000_000,
        min_bitrate_bps: 1_500_000,
        max_bitrate_bps: 60_000_000,
        profile,
        is_wired_lan: false,
        base_fps_cap: 60,
    });
    let mut fec = HybridFecCodec::new();
    let mut rng = DeterministicRng::new(0xCAFE_0003);

    // 60 cycles (3 seconds) of WAN 5% random loss with FLAT 18ms OWD (no queueing congestion!).
    let mut last = gcc.last_decision();
    for i in 0..60u64 {
        let jitter_us = ((rng.next_u64() % 800) as i64) - 400;
        let sample = CongestionSample {
            now_ms: i * 50,
            owd_us: Some(18_000 + jitter_us),
            owd_gradient_us: 80,
            rtt_us: 36_000,
            rx_bitrate_bps: 24_000_000,
            loss_rate_permille: 50, // 5% random loss
            burst_loss_x100: 115,
            decode_p95_us: 2_500,
            frame_interval_us: 16_667,
            data_shards: 16,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        last = gcc.on_telemetry(&sample);
    }

    // Must NOT misclassify flat-OWD 5% random loss as queueing congestion!
    assert_eq!(last.usage, BandwidthUsage::Normal);
    assert!(
        last.target_bitrate_bps >= 18_000_000,
        "flat-OWD 5% random loss must NOT trigger repeated 0.85x collapse (got {})",
        last.target_bitrate_bps
    );
    assert!(
        last.fec_parity_ratio >= 0.16 && last.fec_parity_ratio <= 0.35,
        "WAN 5% loss must elevate adaptive FEC parity (got {:.3})",
        last.fec_parity_ratio
    );
    assert!(last.use_ltr_refresh, "WAN 5% loss must enable LTR recovery");

    // Simulate 200 video frames (K=16 shards) over 5% random loss -> verify >= 98% recovery!
    let k = 16usize;
    let m = last.fec_decision.parity_shards;
    let mut recovered_frames = 0usize;
    let total_frames = 200usize;
    for f in 0..total_frames {
        let mut drops = vec![false; k + m];
        for d in &mut drops {
            if rng.next_f64() < 0.05 {
                *d = true;
            }
        }
        if simulate_fec_frame_recovery(&mut fec, k, m, 1024, f as u64, &drops) {
            recovered_frames += 1;
        }
    }
    let recovery_pct = (recovered_frames as f64) * 100.0 / (total_frames as f64);
    assert!(
        recovery_pct >= 98.0,
        "P3 5% random loss FEC recovery must be >= 98% (got {recovery_pct:.1}% with K={k}, M={m})"
    );
}

#[test]
fn p4_wan_10pct_gilbert_elliott_burst_loss_fec_recovery() {
    let profile = PathProfile::default(); // WanP2p
    let mut gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 20_000_000,
        min_bitrate_bps: 1_500_000,
        max_bitrate_bps: 50_000_000,
        profile,
        is_wired_lan: false,
        base_fps_cap: 60,
    });
    let mut fec = HybridFecCodec::new();
    let mut rng = DeterministicRng::new(0xD00D_0004);

    // Deterministic Gilbert-Elliott 2-state Markov burst channel (~10% loss, mean burst ~2.5):
    // P(Good->Bad) = 0.044, P(Bad->Good) = 0.40 => steady-state Bad prob = 0.044 / 0.444 ~= 9.9%,
    // mean burst run length = 1 / 0.40 = 2.5 packets.
    let p_g2b = 0.044f64;
    let p_b2g = 0.40f64;

    let sample = CongestionSample {
        now_ms: 500,
        owd_us: Some(22_000),
        owd_gradient_us: 150,
        rtt_us: 44_000,
        rx_bitrate_bps: 18_000_000,
        loss_rate_permille: 100, // 10% bursty loss
        burst_loss_x100: 250,    // mean burst 2.5 packets
        decode_p95_us: 2_800,
        frame_interval_us: 16_667,
        data_shards: 20,
        is_key_or_ltr_frame: false,
        in_migration_protection: false,
    };
    let decision = gcc.on_telemetry(&sample);
    assert!(
        decision.fec_parity_ratio >= 0.25 && decision.fec_parity_ratio <= 0.35,
        "10% WAN burst loss should raise FEC toward cap without exceeding 35% (got {:.3})",
        decision.fec_parity_ratio
    );
    assert!(decision.use_ltr_refresh);

    // Run 200 frames through the Gilbert-Elliott channel with K=20, M=decision.parity_shards (~7).
    let k = 20usize;
    let m = decision.fec_decision.parity_shards;
    let mut in_bad_state = false;
    let mut total_pkts = 0usize;
    let mut dropped_pkts = 0usize;
    let mut recovered_frames = 0usize;
    let mut uncoded_survived_frames = 0usize;
    let mut mds_recoverable_frames = 0usize;
    let mut mds_recovered_frames = 0usize;
    let total_frames = 200usize;

    for f in 0..total_frames {
        let mut drops = vec![false; k + m];
        for d in &mut drops {
            total_pkts += 1;
            if in_bad_state {
                *d = true;
                dropped_pkts += 1;
                if rng.next_f64() < p_b2g {
                    in_bad_state = false;
                }
            } else if rng.next_f64() < p_g2b {
                in_bad_state = true;
                *d = true;
                dropped_pkts += 1;
            }
        }
        let dropped_in_frame = drops.iter().filter(|&&d| d).count();
        let dropped_data_in_frame = drops[..k].iter().filter(|&&d| d).count();
        if dropped_data_in_frame == 0 {
            uncoded_survived_frames += 1;
        }
        let ok = simulate_fec_frame_recovery(&mut fec, k, m, 960, f as u64, &drops);
        if dropped_in_frame <= m {
            mds_recoverable_frames += 1;
            if ok {
                mds_recovered_frames += 1;
            }
        }
        if ok {
            recovered_frames += 1;
        }
    }

    let actual_loss_pct = (dropped_pkts as f64) * 100.0 / (total_pkts as f64);
    let recovery_pct = (recovered_frames as f64) * 100.0 / (total_frames as f64);
    assert!(
        (6.0..=15.0).contains(&actual_loss_pct),
        "Gilbert-Elliott channel should produce ~10% loss (got {actual_loss_pct:.1}%)"
    );
    assert_eq!(
        mds_recovered_frames, mds_recoverable_frames,
        "Cauchy GF(2^8) RS-FEC must recover 100% of frames with <= M={m} burst erasures"
    );
    assert!(
        recovery_pct >= 80.0 && recovered_frames > uncoded_survived_frames * 2,
        "P4 10% burst RS-FEC recovery must be >= 80% and vastly beat uncoded survival (got {recovery_pct:.1}% vs uncoded {uncoded_survived_frames}/{total_frames}, K={k}, M={m})"
    );

    // Verify 0x03 N=4 forward-redundant input channel recovers every event under <= 3-pkt bursts!
    let mut received_input_seqs = HashSet::new();
    let total_input_events = 200u32;
    let mut burst_state = false;
    let mut consecutive_lost = 0u32;
    for seq in 1..=total_input_events {
        let dropped = if burst_state {
            consecutive_lost += 1;
            if consecutive_lost >= 3 || rng.next_f64() < p_b2g {
                burst_state = false;
            }
            true
        } else if rng.next_f64() < p_g2b {
            burst_state = true;
            consecutive_lost = 1;
            true
        } else {
            false
        };
        if !dropped {
            // Each packet carries seq and its N-1 = 3 most recent historical events.
            for delta in 0..4u32 {
                if seq > delta {
                    received_input_seqs.insert(seq - delta);
                }
            }
        }
    }
    assert!(
        received_input_seqs.len() >= (total_input_events as usize - 3),
        "N=4 redundant input channel must preserve continuous input state under 10% bursts"
    );
}

#[test]
fn p5_bandwidth_drop_50mbps_to_8mbps_gcc_convergence() {
    let profile = PathProfile::default();
    let mut gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 45_000_000,
        min_bitrate_bps: 1_000_000,
        max_bitrate_bps: 60_000_000,
        profile,
        is_wired_lan: false,
        base_fps_cap: 144,
    });
    let mut pacer = MicrosecondPacer::new(45_000_000);

    // Deterministic FIFO queue bottleneck simulator (50ms telemetry step):
    // - 0..1.5 s:   50 Mbps capacity
    // - 1.5..6.5 s: 8 Mbps capacity (sudden bottleneck drop!)
    // - 6.5..16.5 s: 35 Mbps capacity (recovery!)
    let base_owd_us = 10_000i64;
    let mut queue_bits = 0.0f64;
    let mut prev_owd_us = base_owd_us;
    let mut saw_overusing = false;
    let mut converged_under_8mbps = 0u32;
    let mut max_after_recovery = 0u64;

    for step in 0..330u64 {
        let now_ms = step * 50;
        let capacity_bps: f64 = if now_ms < 1_500 {
            50_000_000.0
        } else if now_ms < 6_500 {
            8_000_000.0
        } else {
            35_000_000.0
        };

        let last = gcc.last_decision();
        let send_wire_bps = (last.target_bitrate_bps as f64) * (1.0 + last.fec_parity_ratio);
        let dt_s = 0.050f64;
        let offered_bits = send_wire_bps * dt_s;
        let max_drain_bits = capacity_bps * dt_s;
        let max_queue_bits = capacity_bps * 0.25; // 250ms router buffer cap

        let total_bits = queue_bits + offered_bits;
        let (delivered_bits, dropped_bits) = if total_bits > max_queue_bits + max_drain_bits {
            let overflow = total_bits - (max_queue_bits + max_drain_bits);
            queue_bits = max_queue_bits;
            (max_drain_bits, overflow)
        } else if total_bits > max_drain_bits {
            queue_bits = total_bits - max_drain_bits;
            (max_drain_bits, 0.0)
        } else {
            queue_bits = 0.0;
            (total_bits, 0.0)
        };

        let q_delay_us = ((queue_bits / capacity_bps) * 1_000_000.0).round() as i64;
        let owd_us = base_owd_us + q_delay_us;
        let owd_grad_us = (owd_us - prev_owd_us).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        prev_owd_us = owd_us;

        let rx_bps = (delivered_bits / dt_s).round() as u64;
        let loss_permille = if offered_bits > 0.0 {
            ((dropped_bits / offered_bits) * 1000.0).clamp(0.0, 1000.0) as u16
        } else {
            0
        };

        let sample = CongestionSample {
            now_ms,
            owd_us: Some(owd_us),
            owd_gradient_us: owd_grad_us,
            rtt_us: (owd_us * 2) as u64,
            rx_bitrate_bps: rx_bps,
            loss_rate_permille: loss_permille,
            burst_loss_x100: if loss_permille > 0 { 180 } else { 100 },
            decode_p95_us: 2_000,
            frame_interval_us: 6_944,
            data_shards: 12,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        let decision = gcc.on_telemetry(&sample);
        gcc.apply_to_pacer(&mut pacer);

        if decision.usage == BandwidthUsage::Overusing {
            saw_overusing = true;
            assert!(
                decision.fec_parity_ratio <= 0.15 + 1e-6,
                "FEC must stay capped <= 15% during active queueing congestion"
            );
        }
        if (3_500..6_500).contains(&now_ms) && decision.target_bitrate_bps <= 8_000_000 {
            converged_under_8mbps += 1;
        }
        if now_ms >= 10_000 {
            max_after_recovery = max_after_recovery.max(decision.target_bitrate_bps);
        }
    }

    assert!(saw_overusing, "50Mbps -> 8Mbps drop must trigger BandwidthUsage::Overusing");
    assert!(
        converged_under_8mbps >= 40,
        "GCC-lite must converge below 8 Mbps bottleneck promptly (converged steps={converged_under_8mbps})"
    );
    assert!(
        max_after_recovery >= 16_000_000,
        "GCC-lite must smoothly recover bitrate once link rises back to 35 Mbps (max={max_after_recovery})"
    );

    // Also validate §5.5 2D dual-bottleneck: pure decoder overload steps down FPS (144->90)
    // with 5s hysteresis WITHOUT needlessly collapsing video bitrate!
    let mut dec_gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 30_000_000,
        profile: PathProfile::Lan { fec_ratio_pct: 5 },
        is_wired_lan: true,
        base_fps_cap: 144,
        ..GccLiteConfig::default()
    });
    let dec_sample = CongestionSample {
        now_ms: 1_000,
        owd_us: Some(600),
        owd_gradient_us: 10,
        rtt_us: 1_200,
        rx_bitrate_bps: 30_000_000,
        loss_rate_permille: 0,
        burst_loss_x100: 100,
        decode_p95_us: 6_000,     // > 0.80 * 6_944 = 5_555 us -> decode bottleneck!
        frame_interval_us: 6_944, // 144 Hz
        data_shards: 10,
        is_key_or_ltr_frame: false,
        in_migration_protection: false,
    };
    let d1 = dec_gcc.on_telemetry(&dec_sample);
    assert_eq!(d1.bottleneck, BottleneckKind::DecodeOverload);
    assert_eq!(d1.recommended_fps_cap, Some(90));
    assert!(d1.target_bitrate_bps >= 27_000_000);
    // Within 5s hysteresis window, FPS cap must NOT oscillate/step again prematurely.
    let mut dec_sample_2 = dec_sample;
    dec_sample_2.now_ms = 2_000;
    let d2 = dec_gcc.on_telemetry(&dec_sample_2);
    assert_eq!(d2.recommended_fps_cap, Some(90));
}

#[tokio::test]
async fn p6_high_rtt_15s_cgnat_keepalive_and_zero_hijack() {
    // 1. High RTT (45 ms > 25 ms) MUST activate LTR refresh per §5.6.4 even with 0% loss.
    let wan_profile = PathProfile::default();
    let mut gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 15_000_000,
        profile: wan_profile,
        is_wired_lan: false,
        ..GccLiteConfig::default()
    });
    let high_rtt_sample = CongestionSample {
        now_ms: 100,
        owd_us: Some(22_500),
        owd_gradient_us: 20,
        rtt_us: 45_000,
        rx_bitrate_bps: 15_000_000,
        loss_rate_permille: 0,
        burst_loss_x100: 100,
        decode_p95_us: 2_000,
        frame_interval_us: 16_667,
        data_shards: 10,
        is_key_or_ltr_frame: false,
        in_migration_protection: false,
    };
    assert!(high_rtt_sample.rtt_us > GCC_HIGH_RTT_LTR_THRESHOLD_US);
    let decision = gcc.on_telemetry(&high_rtt_sample);
    assert!(decision.use_ltr_refresh);

    // 2. 15 s CGNAT Keepalive State Machine (active WAN only; standby locked at 45 s).
    assert_eq!(CGNAT_KEEPALIVE_INTERVAL_SEC, 15);
    assert_eq!(SIGNAL_HEARTBEAT_INTERVAL_SEC, 45);
    let mut ka = CgnatKeepaliveStateMachine::new(1_000);
    assert_eq!(ka.interval_ms(), 15_000);

    // Suppressed in standby mode (`session_active = false`).
    assert!(
        ka.poll_keepalive(false, wan_profile, NetPathType::WanStunConeP2p, 30_000, 30_000_000)
            .is_none()
    );
    // Suppressed while active traffic flowed < 15s ago.
    ka.on_data_tx(5_000);
    assert!(
        ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 19_999, 19_999_000)
            .is_none()
    );
    // Fires at exact >= 15s silence with ZERO heap allocations!
    let (ka_frame, allocs_ka) = count_allocs(|| {
        ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 20_000, 20_000_000)
    });
    assert_eq!(allocs_ka, 0, "CgnatKeepaliveStateMachine hot path must be zero-alloc");
    let ka_frame = ka_frame.expect("15s idle on WanP2p must emit CgnatKeepalive");
    assert_eq!(ka_frame.kind, PathProbeKind::CgnatKeepalive);
    assert_eq!(ka.keepalives_sent(), 1);

    // Matching ACK resets missed count.
    let ka_ack = PathProbeFrame::new_cgnat_keepalive_ack(
        ka_frame.path_type,
        ka_frame.challenge_nonce,
        ka_frame.tx_ts_us,
    );
    assert!(ka.on_keepalive_ack(&ka_ack, 20_045));
    assert_eq!(ka.keepalives_acked(), 1);
    assert!(!ka.is_mapping_stale());

    // 3 consecutive unacknowledged keepalives declare NAT mapping stale.
    let _ = ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 36_000, 36_000_000);
    let _ = ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 52_000, 52_000_000);
    let _ = ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 68_000, 68_000_000);
    let _ = ka.poll_keepalive(true, wan_profile, NetPathType::WanStunConeP2p, 84_000, 84_000_000);
    assert!(ka.is_mapping_stale());

    // 3. Sudden 50 ms transient jitter spike (doc P2/P6 resilience): verify no latency snowball
    //    or permanent bitrate collapse, and clean return to Normal state after spike passes.
    let mut spike_gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 20_000_000,
        min_bitrate_bps: 1_500_000,
        max_bitrate_bps: 40_000_000,
        profile: wan_profile,
        is_wired_lan: false,
        base_fps_cap: 60,
    });
    for i in 0..40u64 {
        let now_ms = i * 50;
        // Inject a single 50 ms transient spike at step 10..11, then immediately return to 20 ms base OWD.
        let owd_us = if i == 10 || i == 11 { 70_000 } else { 20_000 };
        let grad_us = if i == 10 {
            50_000
        } else if i == 12 {
            -50_000
        } else {
            0
        };
        let s = CongestionSample {
            now_ms,
            owd_us: Some(owd_us),
            owd_gradient_us: grad_us,
            rtt_us: (owd_us * 2) as u64,
            rx_bitrate_bps: 20_000_000,
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            decode_p95_us: 2_000,
            frame_interval_us: 16_667,
            data_shards: 10,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        let _ = spike_gcc.on_telemetry(&s);
    }
    assert_eq!(
        spike_gcc.current_usage(),
        BandwidthUsage::Normal,
        "transient 50 ms jitter spike must drain cleanly back to Normal without snowball"
    );
    assert!(
        spike_gcc.current_target_bitrate_bps() >= 14_000_000,
        "transient 50 ms jitter spike must not collapse bitrate permanently (got {})",
        spike_gcc.current_target_bitrate_bps()
    );

    // 4. Real UDP encrypted CGNAT keepalive exchange + zero forged hijack under high RTT.
    let sid = 0x1357_2468u32;
    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Cs4,
    )
    .expect("bind host");
    let client_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Ef,
    )
    .expect("bind client");
    let rogue = UdpSocket::bind("127.0.0.1:0").await.expect("bind rogue");

    let (mut host_sess, mut client_sess) =
        build_crypto_pair(sid, client_mux.local_addr(), host_mux.local_addr());
    let mut pool = ArenaSlabPool::new();

    // Send real encrypted 52-byte CGNAT keepalive from Client -> Host.
    let sent = send_path_probe_frame(
        &client_mux,
        &mut pool,
        &mut client_sess,
        &ka_frame,
        host_mux.local_addr(),
    )
    .await
    .expect("send encrypted cgnat keepalive");
    assert_eq!(sent, PATH_PROBE_ENCRYPTED_WIRE_BYTES);

    // Rogue floods 5 forged packets with valid SessionID before Host processes the keepalive.
    for fake_seq in 500u32..505u32 {
        let mut fake = [0u8; PATH_PROBE_ENCRYPTED_WIRE_BYTES];
        fake[0] = ChannelId::ProbeHeartbeat as u8;
        fake[1] = zb_proto::OuterFlags::ENCRYPTED.bits();
        fake[4..8].copy_from_slice(&sid.to_le_bytes());
        fake[8..12].copy_from_slice(&fake_seq.to_le_bytes());
        rogue
            .send_to(&fake, host_mux.local_addr())
            .await
            .expect("send rogue");
    }

    let rx_idx = pool.acquire().expect("rx slot");
    let mut valid_keepalive_received = false;
    let mut rejected_forged_count = 0usize;
    for _ in 0..6 {
        let slot = pool.slot_mut(rx_idx).expect("slot");
        match tokio::time::timeout(
            Duration::from_secs(1),
            host_mux.recv_dispatch_slot(slot, Some(&mut host_sess)),
        )
        .await
        .expect("recv timeout")
        {
            Ok(MuxEvent::EncryptedData {
                channel: ChannelId::ProbeHeartbeat,
                payload_len,
                src,
                migrated,
                ..
            }) => {
                assert_eq!(src, client_mux.local_addr());
                assert!(!migrated);
                let decoded = PathProbeFrame::decode(
                    &slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + payload_len],
                )
                .expect("decode keepalive");
                assert_eq!(decoded, ka_frame);
                valid_keepalive_received = true;
            }
            Err(MuxError::Crypto(zb_crypto::CryptoError::AuthFailed)) => {
                rejected_forged_count += 1;
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }
    pool.release(rx_idx).expect("release");

    assert!(valid_keepalive_received);
    assert_eq!(rejected_forged_count, 5);
    assert_eq!(host_sess.active_peer_addr(), client_mux.local_addr());
}

#[test]
fn v014_120hz_gcc_lite_cruise_stability_zero_fps_guard_and_time_normalized_gradient() {
    use zb_net::ClockSyncTracker;

    // 1. Clean 120Hz Wi-Fi steady stream (~30 Mbps media on 50 Mbps link):
    //    GCC-lite must settle smoothly in cruise band without sawtooth probing oscillation.
    let profile = PathProfile::Lan { fec_ratio_pct: 6 };
    let mut gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 35_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 100_000_000,
        profile,
        is_wired_lan: false,
        base_fps_cap: 120,
    });
    let mut bitrates = Vec::with_capacity(200);
    for i in 0..200u64 {
        let now_ms = i * 50; // 10 seconds at 50ms telemetry cadence
        let s = CongestionSample {
            now_ms,
            owd_us: Some(1_800 + ((i % 4) as i64) * 80),
            owd_gradient_us: 20,
            rtt_us: 3_600,
            rx_bitrate_bps: 30_000_000,
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            decode_p95_us: 1_500,
            frame_interval_us: 8_333, // 120 Hz
            data_shards: 10,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        let (dec, allocs) = count_allocs(|| gcc.on_telemetry(&s));
        assert_eq!(allocs, 0, "GccLiteController::on_telemetry must remain zero-alloc");
        bitrates.push(dec.target_bitrate_bps);
        // Steady cruise pacing gain must stay <= 1.15x wire rate (not bursty 1.20x) once cruising.
        if i >= 20 {
            let max_expected_pace =
                ((dec.target_bitrate_bps as f64) * (1.0 + dec.fec_parity_ratio) * 1.15) as u64
                    + 10_000;
            assert!(
                dec.pacing_rate_bps <= max_expected_pace,
                "120Hz steady cruise pacing too aggressive: pace={} target={}",
                dec.pacing_rate_bps,
                dec.target_bitrate_bps
            );
        }
    }
    let tail_min = *bitrates[20..].iter().min().unwrap();
    let tail_max = *bitrates[20..].iter().max().unwrap();
    assert!(
        tail_max - tail_min <= 4_000_000,
        "120Hz steady link must not sawtooth-oscillate (min={tail_min}, max={tail_max})"
    );

    // 2. 0fps / static screen low-motion jitter blip must NOT collapse bitrate to rx_bitrate_bps.
    let mut idle_gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 40_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: 100_000_000,
        profile,
        is_wired_lan: false,
        base_fps_cap: 120,
    });
    for i in 0..8u64 {
        let s = CongestionSample {
            now_ms: i * 50,
            owd_us: Some(2_000 + (i as i64) * 1_500), // brief 10.5ms jitter ramp
            owd_gradient_us: 1_500,
            rtt_us: 12_000,
            rx_bitrate_bps: 1_000_000, // 0fps static desktop media rate
            loss_rate_permille: 0,
            burst_loss_x100: 100,
            decode_p95_us: 1_200,
            frame_interval_us: 8_333,
            data_shards: 4,
            is_key_or_ltr_frame: false,
            in_migration_protection: false,
        };
        let _ = idle_gcc.on_telemetry(&s);
    }
    assert!(
        idle_gcc.current_target_bitrate_bps() >= 20_000_000,
        "0fps low-motion jitter blip must not collapse bitrate to 1 Mbps (got {})",
        idle_gcc.current_target_bitrate_bps()
    );

    // 3. Time-normalized OWD gradient: identical 20ms/s queue growth produces matching gradients
    //    at 60Hz (16_667us step) and 120Hz (8_333us step) rather than 2x sensitivity at 120Hz.
    let mut clk60 = ClockSyncTracker::new();
    let mut clk120 = ClockSyncTracker::new();
    let mut g60 = 0i32;
    let mut g120 = 0i32;
    for i in 0..10u64 {
        let t60 = i * 16_667;
        let q60 = (t60 * 20) / 1_000; // +20 ms per second = +1000 us per 50 ms
        let (_, g) = clk60.record_owd_sample(t60, t60 + 2_000 + q60);
        g60 = g;

        let t120 = i * 8_333;
        let q120 = (t120 * 20) / 1_000;
        let (_, g2) = clk120.record_owd_sample(t120, t120 + 2_000 + q120);
        g120 = g2;
    }
    assert!(
        (g60 - g120).abs() <= 80 && (g120 - 2_000).abs() <= 80,
        "60Hz ({g60}) and 120Hz ({g120}) OWD gradients must match ~2000us/100ms"
    );
}

#[test]
fn v014_b4_high_refresh_4k144_1080p240_pacer_and_gcc_stepdown() {
    // 1. 4K@144Hz @ 120 Mbps (frame interval 6_944 us, 180 packets) stays within 35% * T_frame (~2430 us).
    let mut pacer_4k = MicrosecondPacer::for_high_refresh(120_000_000);
    pacer_4k.begin_frame(6_944, 180);
    let mut last_ts = 0u64;
    let (_, allocs_4k) = count_allocs(|| {
        for _ in 0..180 {
            last_ts = pacer_4k.schedule_packet(ChannelId::VideoStream, 1300, 0);
        }
    });
    assert_eq!(allocs_4k, 0, "4K@144 MicrosecondPacer hot path must be zero-alloc");
    assert!(
        last_ts <= (6_944 * 35) / 100,
        "4K@144 180-packet burst exceeded 35% frame pacing budget: {last_ts} us"
    );

    // 2. 1080p@240Hz @ 65 Mbps (frame interval 4_166 us, 120 packets) stays within 35% * T_frame (~1458 us).
    let mut pacer_240 = MicrosecondPacer::for_high_refresh(65_000_000);
    pacer_240.begin_frame(4_166, 120);
    let mut last_240 = 0u64;
    for _ in 0..120 {
        last_240 = pacer_240.schedule_packet(ChannelId::VideoStream, 1200, 0);
    }
    assert!(
        last_240 <= (4_166 * 35) / 100,
        "1080p@240 120-packet burst exceeded 35% frame pacing budget: {last_240} us"
    );
    // 0x03 urgent input always bypasses video backlog at t = 0.
    assert_eq!(pacer_240.schedule_packet(ChannelId::RealtimeInput, 48, 100), 100);

    // 3. GCC-lite 240Hz decode overload steps down 240 -> 144 -> 90 -> 60 cleanly with 5s hysteresis
    //    and supports 150 Mbps ceiling for 4K@144 + FEC wire headroom.
    assert_eq!(zb_net::GCC_DEFAULT_MAX_BITRATE_BPS, 150_000_000);
    let mut gcc = GccLiteController::new(GccLiteConfig {
        initial_bitrate_bps: 120_000_000,
        min_bitrate_bps: 2_000_000,
        max_bitrate_bps: zb_net::GCC_DEFAULT_MAX_BITRATE_BPS,
        profile: PathProfile::Lan { fec_ratio_pct: 5 },
        is_wired_lan: true,
        base_fps_cap: 240,
    });
    let mk_dec_overload = |now_ms: u64, frame_interval_us: u32, decode_p95_us: u32| CongestionSample {
        now_ms,
        owd_us: Some(500),
        owd_gradient_us: 0,
        rtt_us: 1_000,
        rx_bitrate_bps: 115_000_000,
        loss_rate_permille: 0,
        burst_loss_x100: 100,
        decode_p95_us,
        frame_interval_us,
        data_shards: 16,
        is_key_or_ltr_frame: false,
        in_migration_protection: false,
    };
    let d1 = gcc.on_telemetry(&mk_dec_overload(1_000, 4_166, 3_600));
    assert_eq!(d1.bottleneck, BottleneckKind::DecodeOverload);
    assert_eq!(d1.recommended_fps_cap, Some(144));
    let d2 = gcc.on_telemetry(&mk_dec_overload(6_500, 6_944, 6_000));
    assert_eq!(d2.recommended_fps_cap, Some(90));
    let d3 = gcc.on_telemetry(&mk_dec_overload(12_000, 11_111, 9_500));
    assert_eq!(d3.recommended_fps_cap, Some(60));
}
