//! Hard M1 Gate: `dhat` Zero Dynamic Heap Allocation Verification
//!
//! Uses `#[global_allocator] static ALLOC: dhat::Alloc = dhat::Alloc;` and
//! `dhat::Profiler::builder().testing().build()` to prove **EXACTLY `0` dynamic heap allocations**
//! (`delta_blocks == 0`, `delta_bytes == 0`) across:
//! 1. **10,000 iterations** of the streaming media hot path (`ArenaSlabPool::acquire` ->
//!    `VideoPacketHeader` + `OuterHeader` write -> `ZbAeadCipher::encrypt_in_place` ->
//!    `SpscRingBuffer` transfer -> `AntiReplayTracker::decrypt_and_commit` -> `ArenaSlabPool::release`);
//! 2. **10,000 iterations** of the standby `45s` signaling heartbeat loop (`StandbySignalClient`
//!    16B ping/pong encode + `8 KiB` `StandbyRingBuffer` push/pop wraparound +
//!    `StandbyDaemonController` zero-alloc standby tick).

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use std::sync::Arc;
use zb_crypto::{AntiReplayTracker, CipherSuite, SessionAead, ZbAeadCipher};
use zb_daemon::{
    DaemonRole, HostDesktopBridge, LocalIpcServer, PrivacyScreenWatchdog, SESSION_RECLAIM_DELAY_MS,
    StandbyDaemonController,
};
use zb_net::{
    STANDBY_HEARTBEAT_FRAME_BYTES, StandbyHeartbeatFrame, StandbyMsgKind, StandbyRingBuffer,
    StandbySignalClient,
};
use zb_proto::{
    ARENA_SLAB_SLOT_COUNT, ArenaSlabPool, ChannelId, DeviceCode9, DeviceId, OuterFlags,
    OuterHeader, SIGNAL_HEARTBEAT_INTERVAL_SEC, SpscRingBuffer, VideoPacketHeader,
    build_implicit_nonce, parse_video_header, slot_commit_payload, slot_parse_outer_header,
    slot_payload_slice, slot_payload_writer, slot_write_outer_header,
};

const HOT_PATH_ITERATIONS: u64 = 10_000;
const STANDBY_HEARTBEAT_ITERATIONS: u64 = 10_000;

#[test]
fn gate_m1_zero_dynamic_heap_allocations_streaming_and_standby() {
    let _profiler = dhat::Profiler::builder().testing().build();

    // ========================================================================
    // 1. Streaming Hot Path: 10,000 Iterations — MUST be 0 heap allocations
    // ========================================================================
    let mut pool = ArenaSlabPool::new();
    let session_key = [0x5Au8; 32];
    let tx_cipher = ZbAeadCipher::from_key32(CipherSuite::ChaCha20Poly1305, &session_key)
        .expect("init tx cipher");
    let rx_cipher = ZbAeadCipher::from_key32(CipherSuite::ChaCha20Poly1305, &session_key)
        .expect("init rx cipher");
    let mut anti_replay = AntiReplayTracker::new();
    let mut spsc: SpscRingBuffer<u32, 64> = SpscRingBuffer::new();
    let slice_payload = [0xCCu8; 1024];
    let key_epoch = 1u32;
    let session_id = 0x5A42_0001u32;

    let stream_before = dhat::HeapStats::get();

    for seq in 1u64..=HOT_PATH_ITERATIONS {
        // Acquire pre-allocated 1536B cacheline-aligned PacketSlot
        let slab_idx = pool.acquire().expect("slab slot available");
        let slot = pool.slot_mut(slab_idx).expect("valid tx slot");

        // Write 24B VideoPacketHeader + 1024B video slice payload directly into +64B payload region
        let video_hdr = VideoPacketHeader {
            capture_ts_us: seq * 6_944,
            frame_id: seq as u32,
            group_id: (seq & 0xFFFF) as u16,
            pkt_idx: 0,
            data_cnt: 4,
            fec_cnt: 1,
            orig_len: slice_payload.len() as u16,
            slice_idx: (seq & 0x03) as u8,
            codec_flags: 0x01,
        };
        let mut writer = slot_payload_writer(slot);
        writer
            .write_struct(&video_hdr)
            .expect("write video packet header");
        writer
            .write_bytes(&slice_payload)
            .expect("write video slice payload");
        let payload_len = writer.written_len();
        slot_commit_payload(slot, payload_len).expect("commit payload");

        // Back-fill 12B plaintext OuterHeader (AEAD AAD) into headroom [52..64)
        let outer = OuterHeader {
            channel_type: ChannelId::VideoStream as u8,
            flags: (OuterFlags::ENCRYPTED | OuterFlags::DIR_H2C | OuterFlags::KEY_PHASE).bits(),
            hdr_ext: (key_epoch & 0x000F) as u16,
            session_id,
            packet_seq: seq as u32,
        };
        slot_write_outer_header(slot, &outer).expect("write outer header");

        // In-place AEAD encrypt + append 16B Poly1305 tag (0 intermediate buffers)
        let tx_nonce = build_implicit_nonce(true, key_epoch, seq);
        let ct_with_tag_len = tx_cipher
            .encrypt_in_place(slot, 12, payload_len, &tx_nonce)
            .expect("in-place encrypt");

        // Lock-free SPSC handoff across thread boundary
        spsc.try_push(slab_idx).expect("spsc push");
        let rx_idx = spsc.try_pop().expect("spsc pop");

        // Receiver parses AAD OuterHeader, expands 32->64-bit seq, runs two-phase anti-replay + in-place decrypt
        let rx_slot = pool.slot_mut(rx_idx).expect("valid rx slot");
        let parsed_outer = slot_parse_outer_header(rx_slot).expect("parse outer header");
        assert_eq!(parsed_outer.session_id, session_id);
        let full_seq = anti_replay.expand_wire_seq(parsed_outer.packet_seq);
        let rx_nonce = build_implicit_nonce(true, key_epoch, full_seq);
        let dec_len = anti_replay
            .decrypt_and_commit(&rx_cipher, rx_slot, 12, ct_with_tag_len, &rx_nonce, full_seq)
            .expect("two-phase anti-replay decrypt_and_commit");
        assert_eq!(dec_len, payload_len);

        let rx_payload = slot_payload_slice(rx_slot).expect("decrypted payload slice");
        let (parsed_video, parsed_slice) =
            parse_video_header(rx_payload).expect("parse decrypted video header");
        assert_eq!(parsed_video.frame_id, seq as u32);
        assert_eq!(parsed_slice.len(), slice_payload.len());

        // O(1) lock-free return of PacketSlot to ArenaSlabPool
        pool.release(rx_idx).expect("release slab slot");
    }

    let stream_after = dhat::HeapStats::get();
    let stream_delta_blocks = stream_after.total_blocks - stream_before.total_blocks;
    let stream_delta_bytes = stream_after.total_bytes - stream_before.total_bytes;

    assert_eq!(
        stream_delta_blocks, 0,
        "streaming hot path must perform EXACTLY 0 dynamic heap allocations across {HOT_PATH_ITERATIONS} iterations"
    );
    assert_eq!(
        stream_delta_bytes, 0,
        "streaming hot path must allocate EXACTLY 0 heap bytes across {HOT_PATH_ITERATIONS} iterations"
    );
    assert_eq!(pool.available(), ARENA_SLAB_SLOT_COUNT);
    assert_eq!(anti_replay.highest_seq(), HOT_PATH_ITERATIONS);

    // ========================================================================
    // 2. Standby 45s Signaling Heartbeat Loop: 10,000 Iterations — MUST be 0 heap allocations
    // ========================================================================
    let signal_client = StandbySignalClient::new("wss://signal.zerobound.invalid/v1");
    let mut ring = StandbyRingBuffer::new();
    let mut ping_wire = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
    let mut pong_wire = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];

    let bridge = Arc::new(HostDesktopBridge::new());
    let ipc = Arc::new(LocalIpcServer::new(
        DaemonRole::UserAgent,
        "/tmp/zb-zero-alloc-gate.sock",
        DeviceId([0x11; 16]),
        Some(DeviceCode9(100_200_300)),
        "123456",
        Arc::clone(&bridge),
    ));
    let watchdog = Arc::new(PrivacyScreenWatchdog::default());
    let controller = StandbyDaemonController::with_options(
        DaemonRole::UserAgent,
        ipc,
        "wss://signal.zerobound.invalid/v1",
        bridge,
        watchdog,
        0,
        SESSION_RECLAIM_DELAY_MS,
    );

    let standby_before = dhat::HeapStats::get();

    for tick in 0u64..STANDBY_HEARTBEAT_ITERATIONS {
        let now_ms = tick * SIGNAL_HEARTBEAT_INTERVAL_SEC * 1_000;

        // Exercise StandbySignalClient 16B ping encode + 8 KiB ring wraparound
        let ping = signal_client
            .enqueue_standby_ping(now_ms)
            .expect("enqueue standby ping");
        let drained = signal_client
            .drain_tx_heartbeat(&mut ping_wire)
            .expect("drain tx heartbeat");
        assert!(drained);

        // Push/pop through standalone 8 KiB StandbyRingBuffer (~20 full wraparounds over 10,000 ticks)
        ring.push_bytes(&ping_wire).expect("ring push");
        let decoded_ping = ring
            .pop_heartbeat()
            .expect("ring decode")
            .expect("ping frame present");
        assert_eq!(decoded_ping.seq, ping.seq);
        assert_eq!(decoded_ping.msg_kind, StandbyMsgKind::Ping);

        // Encode 16B pong and feed back into StandbySignalClient 8 KiB RX ring
        let pong = StandbyHeartbeatFrame::new_pong(decoded_ping.seq, now_ms + 8);
        pong.encode_into(&mut pong_wire);
        signal_client
            .feed_rx_bytes(&pong_wire)
            .expect("feed rx pong");
        let decoded_pong = signal_client
            .poll_rx_heartbeat()
            .expect("poll rx pong")
            .expect("pong frame present");
        assert_eq!(decoded_pong.seq, ping.seq);
        assert_eq!(decoded_pong.msg_kind, StandbyMsgKind::Pong);

        // Exercise StandbyDaemonController zero-alloc heartbeat tick & pong handler as well
        let ctrl_ping = controller
            .standby_heartbeat_tick_zero_alloc(now_ms, &mut ping_wire)
            .expect("controller standby ping");
        let ctrl_pong_frame = StandbyHeartbeatFrame::new_pong(ctrl_ping.seq, now_ms + 9);
        ctrl_pong_frame.encode_into(&mut pong_wire);
        let ctrl_rx = controller
            .process_standby_pong_zero_alloc(&pong_wire)
            .expect("controller standby pong")
            .expect("controller pong decoded");
        assert_eq!(ctrl_rx.seq, ctrl_ping.seq);
    }

    let standby_after = dhat::HeapStats::get();
    let standby_delta_blocks = standby_after.total_blocks - standby_before.total_blocks;
    let standby_delta_bytes = standby_after.total_bytes - standby_before.total_bytes;

    assert_eq!(
        standby_delta_blocks, 0,
        "standby 45s signaling heartbeat loop must perform EXACTLY 0 dynamic heap allocations across {STANDBY_HEARTBEAT_ITERATIONS} iterations"
    );
    assert_eq!(
        standby_delta_bytes, 0,
        "standby 45s signaling heartbeat loop must allocate EXACTLY 0 heap bytes across {STANDBY_HEARTBEAT_ITERATIONS} iterations"
    );
    assert_eq!(controller.heartbeat_ticks(), STANDBY_HEARTBEAT_ITERATIONS);
    assert!(!controller.has_allocated_session_pool());
}
