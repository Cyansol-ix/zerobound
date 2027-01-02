use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use zb_proto::{
    AEAD_TAG_BYTES, ARENA_SLAB_SLOT_BYTES, ARENA_SLAB_SLOT_COUNT, ArenaSlabPool,
    AudioPacketHeader, ChannelId, ControlFrameType, ControlStreamHeader, CursorShapeMeta,
    CursorUpdateHeader, FecError, IPC_MAGIC, IPC_MAX_PAYLOAD_BYTES, IPC_VERSION, InputEventEntry,
    InputPacketHeader, IpcMsgType, MAX_VARINT_LEN, OuterFlags, OuterHeader, PACKET_HEADROOM_BYTES,
    PACKET_MAX_PAYLOAD_BYTES, ProtoError, PunchProbePacket, SLOT_OUTER_HEADER_OFFSET, SliceReader,
    SliceWriter, SpscRingBuffer, TelemetrySyncPacket, VideoPacketHeader, XorFecGroup, ZbIpcHeader,
    decode_varint, encode_varint, parse_audio_packet, parse_control_packet,
    parse_cursor_shape_meta, parse_cursor_update, parse_input_packet, parse_ipc_frame,
    parse_outer_header, parse_punch_probe, parse_telemetry_packet, parse_video_header,
    ref_audio_header, ref_control_header, ref_cursor_shape_meta, ref_cursor_update,
    ref_outer_header, ref_punch_probe, ref_telemetry_packet, ref_video_header,
    slot_append_aead_tag, slot_commit_payload, slot_index_inbound_wire, slot_parse_outer_header,
    slot_payload_reader, slot_payload_slice, slot_payload_writer, slot_wire_slice,
    slot_write_outer_header, varint_encoded_len, write_audio_header, write_control_header,
    write_cursor_shape_meta, write_cursor_update, write_input_packet, write_ipc_frame,
    write_outer_header, write_punch_probe, write_telemetry_packet, write_video_header,
};

#[test]
fn arena_slab_exhaustion_release_reuse_and_drop() {
    let mut pool = ArenaSlabPool::new();
    assert_eq!(pool.capacity(), ARENA_SLAB_SLOT_COUNT);
    assert_eq!(pool.allocated_bytes(), ARENA_SLAB_SLOT_COUNT * ARENA_SLAB_SLOT_BYTES);
    assert_eq!(pool.available(), ARENA_SLAB_SLOT_COUNT);

    // Base pointer of slot 0 must be 4096-byte page aligned.
    let slot0_ptr = pool.slot_ref(0).unwrap() as *const _ as usize;
    assert_eq!(slot0_ptr % 4096, 0);

    // Exhaust all 4096 slots.
    let mut acquired = Vec::with_capacity(ARENA_SLAB_SLOT_COUNT);
    for expected_rem in (0..ARENA_SLAB_SLOT_COUNT).rev() {
        let idx = pool.acquire().expect("slot should be available");
        assert_eq!(pool.available(), expected_rem);
        assert!(pool.is_acquired(idx));

        let slot = pool.slot_mut(idx).unwrap();
        assert_eq!(slot.slab_idx, idx);
        assert_eq!(slot.payload_offset as usize, PACKET_HEADROOM_BYTES);
        slot.buf[PACKET_HEADROOM_BYTES] = (idx & 0xFF) as u8;
        slot.payload_len = 1;
        slot.total_wire_len = 13;

        acquired.push(idx);
    }

    assert!(pool.acquire().is_none());
    assert_eq!(pool.available(), 0);

    // Out-of-bounds and non-acquired release / shared access checks.
    assert_eq!(
        pool.release(ARENA_SLAB_SLOT_COUNT as u32),
        Err(ProtoError::InvalidSlot(ARENA_SLAB_SLOT_COUNT as u32))
    );
    assert_eq!(
        pool.slot_ref(ARENA_SLAB_SLOT_COUNT as u32).unwrap_err(),
        ProtoError::InvalidSlot(ARENA_SLAB_SLOT_COUNT as u32)
    );
    // SAFETY: Testing error path for out-of-bounds index; no reference is returned.
    assert_eq!(
        unsafe { pool.slot_ref_shared(ARENA_SLAB_SLOT_COUNT as u32) }.unwrap_err(),
        ProtoError::InvalidSlot(ARENA_SLAB_SLOT_COUNT as u32)
    );

    // Verify slot contents before releasing.
    for &idx in &acquired {
        let slot = pool.slot_ref(idx).unwrap();
        assert_eq!(slot.buf[PACKET_HEADROOM_BYTES], (idx & 0xFF) as u8);
        assert_eq!(slot.payload_len, 1);
    }

    // Release all slots and verify double-release and unacquired shared-ref are rejected.
    for &idx in &acquired {
        pool.release(idx).unwrap();
        assert!(!pool.is_acquired(idx));
        assert_eq!(pool.release(idx), Err(ProtoError::InvalidSlot(idx)));
    }
    // SAFETY: Testing error path for unacquired slot 0; no reference is returned.
    assert_eq!(
        unsafe { pool.slot_ref_shared(0) }.unwrap_err(),
        ProtoError::InvalidSlot(0)
    );
    assert_eq!(pool.available(), ARENA_SLAB_SLOT_COUNT);

    // Re-acquire all slots and verify metadata was reset.
    let mut reacquired = Vec::with_capacity(ARENA_SLAB_SLOT_COUNT);
    for _ in 0..ARENA_SLAB_SLOT_COUNT {
        let idx = pool.acquire().expect("reused slot should be available");
        let slot = pool.slot_ref(idx).unwrap();
        assert_eq!(slot.payload_len, 0);
        assert_eq!(slot.total_wire_len, 0);
        assert_eq!(slot.payload_offset as usize, PACKET_HEADROOM_BYTES);
        assert_eq!(slot.slab_idx, idx);
        reacquired.push(idx);
    }
    assert!(pool.acquire().is_none());
    for idx in reacquired {
        pool.release(idx).unwrap();
    }
    drop(pool);
}

#[test]
fn arena_slab_multithreaded_acquire_release_stress() {
    let pool = Arc::new(ArenaSlabPool::new());
    let mut handles = Vec::new();

    for tid in 0..4u32 {
        let pool_ref = Arc::clone(&pool);
        handles.push(thread::spawn(move || {
            for iter in 0..5_000u32 {
                if let Some(idx) = pool_ref.acquire() {
                    // SAFETY: `idx` was just exclusively acquired by this thread and is not
                    // shared with any other thread before `release(idx)`.
                    unsafe {
                        let slot = pool_ref.slot_mut_shared(idx).unwrap();
                        slot.flags = tid ^ iter;
                        slot.payload_len = 64;
                        assert_eq!(pool_ref.slot_ref_shared(idx).unwrap().flags, tid ^ iter);
                    }
                    pool_ref.release(idx).unwrap();
                }
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(pool.available(), ARENA_SLAB_SLOT_COUNT);
}

#[test]
fn spsc_ring_basic_and_drop_cleanup() {
    struct DropTracker {
        _id: usize,
        drops: Arc<AtomicUsize>,
    }
    impl Drop for DropTracker {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    let drops = Arc::new(AtomicUsize::new(0));
    {
        let mut rb: SpscRingBuffer<DropTracker, 8> = SpscRingBuffer::new();
        assert_eq!(rb.capacity(), 8);
        assert!(rb.is_empty());
        assert!(!rb.is_full());
        assert_eq!(rb.len(), 0);

        for id in 0..8 {
            assert!(rb
                .try_push(DropTracker {
                    _id: id,
                    drops: Arc::clone(&drops),
                })
                .is_ok());
        }
        assert!(rb.is_full());
        assert_eq!(rb.len(), 8);
        assert!(rb
            .try_push(DropTracker {
                _id: 99,
                drops: Arc::clone(&drops),
            })
            .is_err());

        // Returning Err(item) dropped item 99 immediately.
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        // Pop 3 items.
        for _ in 0..3 {
            let popped = rb.try_pop().unwrap();
            drop(popped);
        }
        assert_eq!(rb.len(), 5);
        assert_eq!(drops.load(Ordering::Relaxed), 4);
    }
    // Remaining 5 items must be dropped when `rb` is dropped.
    assert_eq!(drops.load(Ordering::Relaxed), 9);
}

#[test]
fn spsc_ring_multithreaded_100k_stress() {
    const TOTAL_ITEMS: u64 = 100_000;
    let (mut prod, mut cons) = SpscRingBuffer::<u64, 1024>::new().split_owned();

    let producer = thread::spawn(move || {
        for seq in 0..TOTAL_ITEMS {
            let mut item = seq;
            while let Err(returned) = prod.try_push(item) {
                item = returned;
                thread::yield_now();
            }
        }
    });

    let consumer = thread::spawn(move || {
        let mut expected = 0u64;
        while expected < TOTAL_ITEMS {
            if let Some(val) = cons.try_pop() {
                assert_eq!(val, expected, "FIFO order violated at {expected}");
                expected += 1;
            } else {
                thread::yield_now();
            }
        }
        assert!(cons.is_empty());
    });

    producer.join().unwrap();
    consumer.join().unwrap();
}

#[test]
fn spsc_split_handles_stress() {
    const TOTAL_ITEMS: usize = 20_000;
    let mut rb = SpscRingBuffer::<usize, 256>::new();
    let (mut prod, mut cons) = rb.split();

    thread::scope(|s| {
        s.spawn(move || {
            for i in 0..TOTAL_ITEMS {
                let mut val = i;
                while let Err(returned) = prod.try_push(val) {
                    val = returned;
                    thread::yield_now();
                }
            }
        });
        s.spawn(move || {
            let mut next = 0usize;
            while next < TOTAL_ITEMS {
                if let Some(v) = cons.try_pop() {
                    assert_eq!(v, next);
                    next += 1;
                } else {
                    thread::yield_now();
                }
            }
        });
    });

    assert!(rb.is_empty());
}

#[test]
fn varint_roundtrip_and_malformed_inputs() {
    let cases = [
        0u64,
        1,
        127,
        128,
        16_383,
        16_384,
        (1 << 21) - 1,
        (1 << 21),
        u32::MAX as u64,
        (1 << 56) - 1,
        u64::MAX - 1,
        u64::MAX,
    ];

    let mut buf = [0u8; MAX_VARINT_LEN];
    for &val in &cases {
        let written = encode_varint(val, &mut buf).unwrap();
        assert_eq!(written, varint_encoded_len(val));
        let (decoded, consumed) = decode_varint(&buf[..written]).unwrap();
        assert_eq!(decoded, val);
        assert_eq!(consumed, written);
    }

    // Small output buffer rejected.
    assert!(matches!(
        encode_varint(128, &mut [0u8; 1]),
        Err(ProtoError::BufferTooSmall { .. })
    ));

    // Empty / unterminated input rejected without panic.
    assert!(matches!(
        decode_varint(&[]),
        Err(ProtoError::BufferTooSmall { .. })
    ));
    assert!(matches!(
        decode_varint(&[0x80, 0x80]),
        Err(ProtoError::BufferTooSmall { .. })
    ));

    // Overflow (> 64 bits on 10th byte) rejected.
    let overflow = [0xFFu8; 10];
    assert_eq!(
        decode_varint(&overflow),
        Err(ProtoError::PayloadTooLarge {
            len: 10,
            max: MAX_VARINT_LEN
        })
    );
}

#[test]
fn all_wire_headers_and_ipc_roundtrip() {
    // Use an aligned backing buffer via ArenaSlabPool slot 0 for both aligned ref_* and parse_*.
    let mut pool = ArenaSlabPool::new();
    let idx = pool.acquire().unwrap();
    let slot = pool.slot_mut(idx).unwrap();
    let aligned_buf = &mut slot.buf[PACKET_HEADROOM_BYTES..];

    // 1. OuterHeader (12B)
    let outer = OuterHeader {
        channel_type: ChannelId::VideoStream as u8,
        flags: (OuterFlags::ENCRYPTED | OuterFlags::DIR_H2C | OuterFlags::URGENT).bits(),
        hdr_ext: 0x000A,
        session_id: 0xDEAD_BEEF,
        packet_seq: 42_001,
    };
    assert_eq!(write_outer_header(&outer, aligned_buf).unwrap(), 12);
    assert_eq!(parse_outer_header(aligned_buf).unwrap().0, outer);
    assert_eq!(*ref_outer_header(aligned_buf).unwrap().0, outer);

    let mut bad_outer = outer;
    bad_outer.channel_type = 0x7E;
    assert_eq!(
        write_outer_header(&bad_outer, aligned_buf),
        Err(ProtoError::UnknownChannel(0x7E))
    );
    aligned_buf[0] = 0x7E;
    assert_eq!(
        parse_outer_header(aligned_buf),
        Err(ProtoError::UnknownChannel(0x7E))
    );

    // 2. VideoPacketHeader (24B)
    let video = VideoPacketHeader {
        capture_ts_us: 123_456_789_012,
        frame_id: 9001,
        group_id: 3,
        pkt_idx: 2,
        data_cnt: 4,
        fec_cnt: 1,
        orig_len: 1148,
        slice_idx: 1,
        codec_flags: 0x65,
    };
    assert_eq!(write_video_header(&video, aligned_buf).unwrap(), 24);
    assert_eq!(parse_video_header(aligned_buf).unwrap().0, video);
    assert_eq!(*ref_video_header(aligned_buf).unwrap().0, video);

    // 3. AudioPacketHeader (16B) + payload
    let audio = AudioPacketHeader {
        capture_ts_us: 999_888_777,
        frame_seq: 55,
        payload_len: 4,
        codec_flags: 0x04,
        red_cnt: 1,
    };
    assert_eq!(write_audio_header(&audio, aligned_buf).unwrap(), 16);
    aligned_buf[16..22].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22]);
    let (parsed_audio, opus, red_tail) = parse_audio_packet(&aligned_buf[..22]).unwrap();
    assert_eq!(parsed_audio, audio);
    assert_eq!(*ref_audio_header(aligned_buf).unwrap().0, audio);
    assert_eq!(opus, &[0xAA, 0xBB, 0xCC, 0xDD]);
    assert_eq!(red_tail, &[0x11, 0x22]);

    // 4. InputPacketHeader (16B) + InputEventEntry (16B x 2)
    let input_hdr = InputPacketHeader {
        client_ts_us: 77_000_111,
        input_seq: 404,
        ack_cursor_hash: 0x1234,
        event_count: 2,
        flags: 0x03,
    };
    let entries = [
        InputEventEntry {
            x_or_dx: -15,
            y_or_dy: 22,
            code_or_aux: 0x04,
            modifiers: 0x01,
            seq_delta: 0,
            ev_type: 2,
        },
        InputEventEntry {
            x_or_dx: 0,
            y_or_dy: 0,
            code_or_aux: 0x1E,
            modifiers: 0x02,
            seq_delta: 1,
            ev_type: 5,
        },
    ];
    let n_written = write_input_packet(&input_hdr, &entries, aligned_buf).unwrap();
    assert_eq!(n_written, 16 + 2 * 16);
    let (parsed_ihdr, iter, tail) = parse_input_packet(&aligned_buf[..n_written]).unwrap();
    assert_eq!(parsed_ihdr, input_hdr);
    assert!(tail.is_empty());
    let decoded_entries: Vec<InputEventEntry> = iter.collect();
    assert_eq!(decoded_entries, entries);

    // 5. CursorUpdateHeader (16B) + CursorShapeMeta (12B)
    let cursor_hdr = CursorUpdateHeader {
        host_ts_us: 888_111,
        cursor_seq: 12,
        cursor_hash: 0xBEEF,
        flags: 0x0F,
        reserved: 0,
    };
    let shape_meta = CursorShapeMeta {
        pos_x: 1920,
        pos_y: 1080,
        width: 32,
        height: 32,
        hotspot_x: 4,
        hotspot_y: 4,
        chunk_idx: 0,
        chunk_total: 1,
    };
    assert_eq!(write_cursor_update(&cursor_hdr, aligned_buf).unwrap(), 16);
    assert_eq!(
        write_cursor_shape_meta(&shape_meta, &mut aligned_buf[16..]).unwrap(),
        12
    );
    assert_eq!(parse_cursor_update(aligned_buf).unwrap().0, cursor_hdr);
    assert_eq!(*ref_cursor_update(aligned_buf).unwrap().0, cursor_hdr);
    assert_eq!(
        parse_cursor_shape_meta(&aligned_buf[16..]).unwrap().0,
        shape_meta
    );
    assert_eq!(
        *ref_cursor_shape_meta(&aligned_buf[16..]).unwrap().0,
        shape_meta
    );

    // 6. ControlStreamHeader (16B)
    let ctrl = ControlStreamHeader {
        conv_seq: 10,
        unacked_sn: 8,
        stream_id: 2,
        wnd: 128,
        payload_len: 5,
        arq_cmd: 1,
        frame_type: ControlFrameType::ClipboardSync as u8,
    };
    assert_eq!(write_control_header(&ctrl, aligned_buf).unwrap(), 16);
    aligned_buf[16..21].copy_from_slice(b"hello");
    let (parsed_ctrl, ctrl_payload, ctrl_tail) = parse_control_packet(&aligned_buf[..21]).unwrap();
    assert_eq!(parsed_ctrl, ctrl);
    assert_eq!(*ref_control_header(aligned_buf).unwrap().0, ctrl);
    assert_eq!(ctrl_payload, b"hello");
    assert!(ctrl_tail.is_empty());

    // 7. TelemetrySyncPacket (56B)
    let telem = TelemetrySyncPacket {
        t1_send_us: 1000,
        t2_recv_us: 1200,
        t3_reply_us: 1250,
        probe_seq: 77,
        decode_p50_us: 1400,
        decode_p95_us: 2100,
        rx_bitrate_kbps: 45_000,
        last_decoded_frame_id: 512,
        owd_gradient_us: -120,
        loss_rate_permille: 5,
        jitter_buffer_us: 1500,
        burst_loss_x100: 120,
        msg_kind: 3,
        render_queue_depth: 1,
    };
    assert_eq!(write_telemetry_packet(&telem, aligned_buf).unwrap(), 56);
    assert_eq!(parse_telemetry_packet(aligned_buf).unwrap().0, telem);
    assert_eq!(*ref_telemetry_packet(aligned_buf).unwrap().0, telem);

    // 8. PunchProbePacket (32B)
    let punch = PunchProbePacket {
        channel_type: ChannelId::PunchProbe as u8,
        msg_kind: 1,
        tier_hint: 4,
        flags: 0x01,
        candidate_id: 63,
        tx_ts_us32: 0xCAFE_BABE,
        session_token: 0x1122_3344,
        hmac_tag: [0x5A; 16],
    };
    assert_eq!(write_punch_probe(&punch, aligned_buf).unwrap(), 32);
    assert_eq!(parse_punch_probe(aligned_buf).unwrap().0, punch);
    assert_eq!(*ref_punch_probe(aligned_buf).unwrap().0, punch);
    aligned_buf[0] = 0x01;
    assert_eq!(
        parse_punch_probe(aligned_buf),
        Err(ProtoError::UnknownChannel(0x01))
    );

    // 9. ZbIpcHeader (16B)
    let ipc_payload = b"zb-ipc-test-payload";
    let ipc_hdr = ZbIpcHeader::new(
        IpcMsgType::SessionRequest,
        777,
        ipc_payload.len() as u32,
        0x02,
    );
    let ipc_bytes = write_ipc_frame(&ipc_hdr, ipc_payload, aligned_buf).unwrap();
    assert_eq!(ipc_bytes, 16 + ipc_payload.len());
    let (parsed_ipc, parsed_body, ipc_tail) = parse_ipc_frame(&aligned_buf[..ipc_bytes]).unwrap();
    assert_eq!(parsed_ipc, ipc_hdr);
    assert_eq!(parsed_body, ipc_payload);
    assert!(ipc_tail.is_empty());

    // Invalid IPC header checks.
    let mut bad_ipc = ipc_hdr;
    bad_ipc.magic = 0x1234;
    assert_eq!(
        write_ipc_frame(&bad_ipc, ipc_payload, aligned_buf),
        Err(ProtoError::InvalidMagic(0x1234))
    );
    bad_ipc.magic = IPC_MAGIC;
    bad_ipc.version = IPC_VERSION + 1;
    assert_eq!(
        write_ipc_frame(&bad_ipc, ipc_payload, aligned_buf),
        Err(ProtoError::UnsupportedVersion(IPC_VERSION + 1))
    );
    bad_ipc.version = IPC_VERSION;
    bad_ipc.payload_len = IPC_MAX_PAYLOAD_BYTES + 1;
    assert_eq!(
        write_ipc_frame(&bad_ipc, ipc_payload, aligned_buf),
        Err(ProtoError::PayloadTooLarge {
            len: (IPC_MAX_PAYLOAD_BYTES + 1) as usize,
            max: IPC_MAX_PAYLOAD_BYTES as usize,
        })
    );

    pool.release(idx).unwrap();
}

#[test]
fn packet_slot_zero_alloc_framing_and_parsing() {
    let mut pool = ArenaSlabPool::new();
    let idx = pool.acquire().unwrap();
    let slot = pool.slot_mut(idx).unwrap();

    // Write VideoPacketHeader + VarInt + payload bytes using SliceWriter on PacketSlot.
    let video_hdr = VideoPacketHeader {
        capture_ts_us: 42_000_000,
        frame_id: 101,
        group_id: 0,
        pkt_idx: 0,
        data_cnt: 3,
        fec_cnt: 1,
        orig_len: 12,
        slice_idx: 0,
        codec_flags: 0x24,
    };
    let written_payload_len = {
        let mut w: SliceWriter<'_> = slot_payload_writer(slot);
        w.write_struct(&video_hdr).unwrap();
        w.write_varint(987_654_321).unwrap();
        w.write_bytes(b"nalu-bytes").unwrap();
        w.written_len()
    };
    slot_commit_payload(slot, written_payload_len).unwrap();

    let outer = OuterHeader {
        channel_type: ChannelId::VideoStream as u8,
        flags: OuterFlags::ENCRYPTED.bits() | OuterFlags::DIR_H2C.bits(),
        hdr_ext: 1,
        session_id: 0x0102_0304,
        packet_seq: 99,
    };
    slot_write_outer_header(slot, &outer).unwrap();
    let tag = [0xA5u8; AEAD_TAG_BYTES];
    slot_append_aead_tag(slot, &tag).unwrap();

    let wire = slot_wire_slice(slot).unwrap();
    assert_eq!(wire.len(), 12 + written_payload_len + AEAD_TAG_BYTES);
    assert_eq!(&wire[wire.len() - AEAD_TAG_BYTES..], &tag);
    assert_eq!(slot_parse_outer_header(slot).unwrap(), outer);
    assert_eq!(slot_payload_slice(slot).unwrap().len(), written_payload_len);

    // Simulate receiving wire bytes into another PacketSlot at SLOT_OUTER_HEADER_OFFSET.
    let wire_copy_len = wire.len();
    let mut wire_tmp = [0u8; 1536];
    wire_tmp[..wire_copy_len].copy_from_slice(wire);

    let rx_idx = pool.acquire().unwrap();
    let rx_slot = pool.slot_mut(rx_idx).unwrap();
    rx_slot.buf[SLOT_OUTER_HEADER_OFFSET..SLOT_OUTER_HEADER_OFFSET + wire_copy_len]
        .copy_from_slice(&wire_tmp[..wire_copy_len]);
    let rx_outer = slot_index_inbound_wire(rx_slot, wire_copy_len, true).unwrap();
    assert_eq!(rx_outer, outer);

    let mut reader: SliceReader<'_> = slot_payload_reader(rx_slot).unwrap();
    let rx_video: VideoPacketHeader = reader.read_struct().unwrap();
    assert_eq!(rx_video, video_hdr);
    assert_eq!(reader.read_varint().unwrap(), 987_654_321);
    assert_eq!(reader.read_bytes(10).unwrap(), b"nalu-bytes");
    assert_eq!(reader.remaining(), 0);

    // Payload exceeding PACKET_MAX_PAYLOAD_BYTES rejected.
    assert!(matches!(
        slot_commit_payload(rx_slot, PACKET_MAX_PAYLOAD_BYTES + 1),
        Err(ProtoError::PayloadTooLarge { .. })
    ));

    // Verify slot_append_aead_tag followed by slot_write_outer_header preserves full wire length.
    slot_commit_payload(rx_slot, 32).unwrap();
    slot_append_aead_tag(rx_slot, &tag).unwrap();
    slot_write_outer_header(rx_slot, &outer).unwrap();
    assert_eq!(slot_wire_slice(rx_slot).unwrap().len(), 12 + 32 + AEAD_TAG_BYTES);

    pool.release(idx).unwrap();
    pool.release(rx_idx).unwrap();
}

#[test]
fn xor_fec_variable_length_recovery_and_errors() {
    let s0 = vec![0x11u8; 1148];
    let s1 = (0..900usize).map(|i| (i * 7) as u8).collect::<Vec<_>>();
    let s2 = (0..1148usize).map(|i| (i ^ 0x5A) as u8).collect::<Vec<_>>();
    let s3 = b"tail-37-bytes-variable-length-shard!!".to_vec(); // 37 bytes

    let shards: [&[u8]; 4] = [&s0, &s1, &s2, &s3];
    let group = XorFecGroup::new(4).unwrap();
    assert_eq!(group.data_shards(), 4);

    let parity_len = XorFecGroup::parity_len(&shards).unwrap();
    assert_eq!(parity_len, 2 + 1148);

    // Zero-allocation encode into caller-owned stack buffer.
    let mut parity_buf = [0u8; 2 + 1148];
    let parity = group.encode(&shards, &mut parity_buf).unwrap();
    assert_eq!(parity.len(), parity_len);

    // Also verify alloc convenience matches byte-for-byte.
    let parity_vec = XorFecGroup::encode_parity_vec(&shards).unwrap();
    assert_eq!(parity, parity_vec.as_slice());

    // Recover each missing shard individually (including shorter tail shard s3!).
    let mut recover_buf = [0u8; 1148];
    for missing in 0..4 {
        let mut present: [Option<&[u8]>; 4] = [Some(&s0), Some(&s1), Some(&s2), Some(&s3)];
        present[missing] = None;

        let (idx, recovered) = group.recover(&present, parity, &mut recover_buf).unwrap();
        assert_eq!(idx, missing);
        assert_eq!(recovered, shards[missing]);

        let (v_idx, v_recovered) = XorFecGroup::recover_missing_vec(&present, parity).unwrap();
        assert_eq!(v_idx, missing);
        assert_eq!(v_recovered, shards[missing]);
    }

    // Verify edge case: zero-length shard mixed with non-empty shards.
    let empty: &[u8] = b"";
    let non_empty: &[u8] = b"abc123";
    let mixed = [empty, non_empty];
    let mut mixed_parity = [0u8; 16];
    let mp = XorFecGroup::encode_parity(&mixed, &mut mixed_parity).unwrap();
    let (r_idx, r_slice) =
        XorFecGroup::recover_missing(&[None, Some(non_empty)], mp, &mut recover_buf).unwrap();
    assert_eq!(r_idx, 0);
    assert_eq!(r_slice, empty);

    // Verify K=1 recovery.
    let single = [b"single-shard".as_slice()];
    let mut single_parity = [0u8; 32];
    let sp = XorFecGroup::encode_parity(&single, &mut single_parity).unwrap();
    let (k1_idx, k1_rec) =
        XorFecGroup::recover_missing(&[None], sp, &mut recover_buf).unwrap();
    assert_eq!(k1_idx, 0);
    assert_eq!(k1_rec, single[0]);

    // Error cases.
    assert_eq!(XorFecGroup::new(0), Err(FecError::EmptyGroup));
    assert_eq!(
        XorFecGroup::recover_missing(&[Some(&s0), Some(&s1)], parity, &mut recover_buf),
        Err(FecError::NoMissingShard)
    );
    assert_eq!(
        XorFecGroup::recover_missing(&[None, None, Some(&s2), Some(&s3)], parity, &mut recover_buf),
        Err(FecError::TooManyMissing { missing: 2 })
    );
    assert_eq!(
        XorFecGroup::recover_missing(&[None, Some(&s1), Some(&s2), Some(&s3)], &[0u8; 1], &mut recover_buf),
        Err(FecError::CorruptParity { len: 1, expected: 2 })
    );
    assert_eq!(
        XorFecGroup::recover_missing(&[None, Some(&s1)], &[0u8; 10], &mut recover_buf),
        Err(FecError::CorruptParity {
            len: 10,
            expected: 2 + s1.len()
        })
    );
    assert_eq!(
        XorFecGroup::recover_missing(&[None, Some(&s1), Some(&s2), Some(&s3)], parity, &mut [0u8; 4]),
        Err(FecError::BufferTooSmall {
            expected: 1148,
            actual: 4
        })
    );
}

#[test]
fn v014_b4_privacy_ctrl_frame_and_image_magic_validation() {
    use zb_proto::{
        PRIVACY_CTRL_FRAME_BYTES, PRIVACY_FLAG_BLOCK_LOCAL_INPUT, PrivacyCtrlFrame, PrivacyMode,
        PrivacyRestoreCode, PrivacyScreensaverStyle, validate_privacy_image_magic,
    };

    let cmd = PrivacyCtrlFrame::command(
        PrivacyMode::Screensaver,
        PrivacyScreensaverStyle::CustomImage,
        true,
        42,
    );
    let mut wire = [0u8; PRIVACY_CTRL_FRAME_BYTES];
    assert_eq!(cmd.encode(&mut wire).unwrap(), PRIVACY_CTRL_FRAME_BYTES);
    let decoded = PrivacyCtrlFrame::decode(&wire).unwrap();
    assert_eq!(decoded, cmd);
    assert!((decoded.flags & PRIVACY_FLAG_BLOCK_LOCAL_INPUT) != 0);

    let packed = cmd.pack_compact_u32();
    let (m, s, f) = PrivacyCtrlFrame::unpack_compact_u32(packed).unwrap();
    assert_eq!(m, PrivacyMode::Screensaver);
    assert_eq!(s, PrivacyScreensaverStyle::CustomImage);
    assert_eq!(f, cmd.flags);

    let report = PrivacyCtrlFrame::status_report(
        PrivacyMode::Off,
        PrivacyScreensaverStyle::SystemMaintenance,
        PrivacyRestoreCode::HeartbeatTimeout,
        43,
    );
    assert_eq!(report.encode(&mut wire).unwrap(), PRIVACY_CTRL_FRAME_BYTES);
    assert_eq!(PrivacyCtrlFrame::decode(&wire).unwrap(), report);

    // Reject invalid enum values.
    wire[0] = 99;
    assert!(PrivacyCtrlFrame::decode(&wire).is_err());

    // Image magic checks (PNG / JPEG / BMP / WebP vs invalid / oversized).
    assert_eq!(
        validate_privacy_image_magic(&[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 1
        ]),
        Some("png")
    );
    assert_eq!(
        validate_privacy_image_magic(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 0, 1]),
        Some("jpg")
    );
    assert_eq!(
        validate_privacy_image_magic(b"BM1234567890"),
        Some("bmp")
    );
    assert_eq!(
        validate_privacy_image_magic(b"RIFF\x00\x00\x00\x00WEBP"),
        Some("webp")
    );
    assert_eq!(validate_privacy_image_magic(b"MZexecutable!"), None);
    assert_eq!(validate_privacy_image_magic(b"short"), None);
}
