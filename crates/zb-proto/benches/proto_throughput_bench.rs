//! M4-T2: 1080p@240Hz & 4K@144Hz Protocol-Layer Throughput & Hot-Path Zero-Allocation Benchmarks.
//!
//! Uses standard Rust `#[test]` harness (no external `criterion` dependency).
//! Verifies:
//! 1. `ArenaSlabPool` (4096 slots x 1536 B = 6.0 MiB) O(1) acquire/release throughput (< 100 ns/op, 0 heap allocs).
//! 2. `SpscRingBuffer` lock-free SPSC single-thread and cross-thread throughput (0 heap allocs).
//! 3. `1080p@240Hz` (240 fps x 4 Slices) and `4K@144Hz` (144 fps x 4 Slices x MTU 1408 B)
//!    end-to-end protocol hot path: `ArenaSlabPool` acquire/release + `OuterHeader` / `VideoPacketHeader`
//!    zero-copy serialize/deserialize + `XorFecGroup` parity generation & single-packet loss recovery,
//!    with 0 heap allocations and single-core per-frame latency far below real-time frame budgets
//!    (`1080p@240Hz < 4.16 ms/frame`, `4K@144Hz < 6.94 ms/frame`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::mem::size_of;
use std::sync::Mutex;
use std::time::Instant;

use zb_proto::{
    ARENA_SLAB_SLOT_BYTES, ARENA_SLAB_SLOT_COUNT, ArenaSlabPool, ChannelId, OuterFlags,
    OuterHeader, PACKET_HEADROOM_BYTES, PACKET_MAX_PAYLOAD_BYTES, SLOT_OUTER_HEADER_OFFSET,
    SpscRingBuffer, VideoPacketHeader, XorFecGroup, ref_outer_header, ref_video_header,
    write_outer_header, write_video_header,
};

// ============================================================================
// 1. Thread-Local Counting Global Allocator for Hot-Path Zero-Alloc Verification
// ============================================================================

struct CountingAllocator;

static BENCH_SERIAL_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static TRACK_THREAD_ALLOCS: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[inline]
fn record_thread_alloc() {
    let _ = TRACK_THREAD_ALLOCS.try_with(|tracking| {
        if tracking.get() {
            let _ = THREAD_ALLOC_COUNT.try_with(|cnt| cnt.set(cnt.get() + 1));
        }
    });
}

// SAFETY: `CountingAllocator` delegates every allocation/deallocation directly to
// `std::alloc::System` with identical `Layout` and pointer arguments, only updating
// a `const`-initialized thread-local counter when tracking is enabled on the current thread.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_thread_alloc();
        // SAFETY: Caller upholds `GlobalAlloc::alloc` layout invariants; forwarded to `System`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_thread_alloc();
        // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed` invariants; forwarded to `System`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_thread_alloc();
        // SAFETY: Caller upholds `GlobalAlloc::realloc` invariants; forwarded to `System`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Caller upholds `GlobalAlloc::dealloc` invariants; forwarded to `System`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAllocator = CountingAllocator;

/// Executes `f` while counting dynamic heap allocations performed on the current thread.
#[inline]
fn measure_thread_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    THREAD_ALLOC_COUNT.with(|c| c.set(0));
    TRACK_THREAD_ALLOCS.with(|t| t.set(true));
    let result = f();
    TRACK_THREAD_ALLOCS.with(|t| t.set(false));
    let count = THREAD_ALLOC_COUNT.with(Cell::get);
    (result, count)
}

// ============================================================================
// 2. ArenaSlabPool O(1) Acquire / Release Benchmark
// ============================================================================

#[test]
fn bench_arena_slab_pool_o1_acquire_release() {
    let _guard = BENCH_SERIAL_LOCK.lock().expect("lock poisoned");

    let pool = ArenaSlabPool::new();
    assert_eq!(pool.capacity(), ARENA_SLAB_SLOT_COUNT);
    assert_eq!(
        pool.allocated_bytes(),
        ARENA_SLAB_SLOT_COUNT * ARENA_SLAB_SLOT_BYTES
    );
    assert_eq!(pool.available(), ARENA_SLAB_SLOT_COUNT);

    // Warm up branch predictor and caches.
    for _ in 0..1_024 {
        let idx = pool.acquire().expect("slot available");
        pool.release(idx).expect("release ok");
    }

    const ITERS: usize = 500_000;
    let (elapsed, single_allocs) = measure_thread_allocs(|| {
        let start = Instant::now();
        for _ in 0..ITERS {
            let idx = black_box(pool.acquire().expect("slot available"));
            pool.release(black_box(idx)).expect("release ok");
        }
        start.elapsed()
    });

    assert_eq!(
        single_allocs, 0,
        "ArenaSlabPool acquire/release hot path must perform 0 heap allocations"
    );
    assert_eq!(pool.available(), ARENA_SLAB_SLOT_COUNT);

    let ns_per_roundtrip = (elapsed.as_nanos() as f64) / (ITERS as f64);
    let mops = (ITERS as f64) / elapsed.as_secs_f64() / 1_000_000.0;

    // Also measure 64-slot burst acquire/release (typical single-frame video slice burst).
    let mut batch = [0u32; 64];
    const BURST_ITERS: usize = 10_000;
    let (burst_elapsed, burst_allocs) = measure_thread_allocs(|| {
        let burst_start = Instant::now();
        for _ in 0..BURST_ITERS {
            for slot in &mut batch {
                *slot = pool.acquire().expect("slot available");
            }
            for &slot in &batch {
                pool.release(slot).expect("release ok");
            }
        }
        burst_start.elapsed()
    });
    assert_eq!(burst_allocs, 0);
    let burst_ns_per_op = (burst_elapsed.as_nanos() as f64) / ((BURST_ITERS * 64) as f64);

    eprintln!(
        "[M4-T2 ArenaSlabPool] slots={} bytes={} single_rt={:.2} ns/op ({:.2} Mops/s) \
         burst64={:.2} ns/op allocs=0",
        pool.capacity(),
        pool.allocated_bytes(),
        ns_per_roundtrip,
        mops,
        burst_ns_per_op,
    );

    assert!(
        ns_per_roundtrip < 100.0,
        "ArenaSlabPool acquire/release roundtrip ({ns_per_roundtrip:.2} ns) exceeded 100 ns budget"
    );
}

// ============================================================================
// 3. SpscRingBuffer Lock-Free Throughput Benchmark
// ============================================================================

#[test]
fn bench_spsc_ring_buffer_lockfree_throughput() {
    let _guard = BENCH_SERIAL_LOCK.lock().expect("lock poisoned");

    // 3a. Single-threaded burst push/pop (zero contention baseline).
    let mut ring = SpscRingBuffer::<u32, 1024>::new();
    const ST_ROUNDS: usize = 4_000;
    const BATCH: usize = 256;
    let total_st_items = ST_ROUNDS * BATCH;

    let mut seq = 0u32;
    let mut checksum = 0u64;
    let (st_elapsed, st_allocs) = measure_thread_allocs(|| {
        let st_start = Instant::now();
        for _ in 0..ST_ROUNDS {
            for _ in 0..BATCH {
                ring.try_push(seq).expect("ring has space");
                seq = seq.wrapping_add(1);
            }
            for _ in 0..BATCH {
                let v = ring.try_pop().expect("ring has item");
                checksum = checksum.wrapping_add(u64::from(v));
            }
        }
        st_start.elapsed()
    });
    assert_eq!(st_allocs, 0);
    let expected_sum = (total_st_items as u64) * ((total_st_items as u64) - 1) / 2;
    assert_eq!(black_box(checksum), expected_sum);

    let st_ns_per_op = (st_elapsed.as_nanos() as f64) / (total_st_items as f64);
    let st_mops = (total_st_items as f64) / st_elapsed.as_secs_f64() / 1_000_000.0;

    // 3b. Cross-thread lock-free producer -> consumer handoff (mirrors T2 -> T3 pipeline boundary).
    const MT_ITEMS: u32 = 500_000;
    let (mut prod, mut cons) = ring.split();
    let mt_start = Instant::now();
    std::thread::scope(|scope| {
        let producer_handle = scope.spawn(move || {
            for i in 0..MT_ITEMS {
                while prod.try_push(i).is_err() {
                    std::hint::spin_loop();
                }
            }
        });

        let mut received = 0u32;
        while received < MT_ITEMS {
            if let Some(val) = cons.try_pop() {
                assert_eq!(val, received, "SPSC FIFO order violated");
                received += 1;
            } else {
                std::hint::spin_loop();
            }
        }
        producer_handle.join().expect("producer thread panicked");
    });
    let mt_elapsed = mt_start.elapsed();
    let mt_ns_per_op = (mt_elapsed.as_nanos() as f64) / (MT_ITEMS as f64);
    let mt_mops = (MT_ITEMS as f64) / mt_elapsed.as_secs_f64() / 1_000_000.0;

    eprintln!(
        "[M4-T2 SpscRingBuffer<u32,1024>] single_thread={:.2} ns/op ({:.2} Mops/s, allocs=0) \
         cross_thread={:.2} ns/op ({:.2} Mops/s)",
        st_ns_per_op, st_mops, mt_ns_per_op, mt_mops,
    );
}

// ============================================================================
// 4. Shared Video Stream Protocol Pipeline Runner (1080p@240Hz & 4K@144Hz)
// ============================================================================

const MAX_DATA_PKTS_PER_SLICE: usize = 24;
const VIDEO_HDR_BYTES: usize = size_of::<VideoPacketHeader>();
const OUTER_HDR_BYTES: usize = size_of::<OuterHeader>();

struct StreamProfileBench {
    name: &'static str,
    target_fps: u32,
    frames_to_run: u32,
    slices_per_frame: usize,
    data_pkts_per_slice: usize,
    slice_data_payload_bytes: usize,
    frame_budget_ms: f64,
}

fn run_video_protocol_pipeline_bench(profile: &StreamProfileBench) {
    assert!(profile.data_pkts_per_slice <= MAX_DATA_PKTS_PER_SLICE);
    assert!(
        VIDEO_HDR_BYTES + profile.slice_data_payload_bytes <= PACKET_MAX_PAYLOAD_BYTES,
        "video header + slice payload must fit within 1408B MTU payload"
    );

    let mut pool = ArenaSlabPool::new();
    let fec_group = XorFecGroup::new(profile.data_pkts_per_slice).expect("valid FEC group");

    // Pre-allocate deterministic source slice payload & recovery scratch buffers outside hot loop.
    let mut src_payload = vec![0u8; profile.slice_data_payload_bytes];
    for (i, b) in src_payload.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(37)) ^ 0xA5) as u8;
    }
    let mut fec_parity_scratch = [0u8; PACKET_MAX_PAYLOAD_BYTES + XorFecGroup::LENGTH_PREFIX_BYTES];
    let mut recovered_scratch = [0u8; PACKET_MAX_PAYLOAD_BYTES];
    let mut slot_indices = [0u32; MAX_DATA_PKTS_PER_SLICE + 1];

    let total_pkts_per_slice = profile.data_pkts_per_slice + 1; // K data + 1 XOR FEC parity
    let total_pkts_per_frame = profile.slices_per_frame * total_pkts_per_slice;
    let wire_bytes_per_data_pkt =
        OUTER_HDR_BYTES + VIDEO_HDR_BYTES + profile.slice_data_payload_bytes;
    let wire_bytes_per_fec_pkt = OUTER_HDR_BYTES
        + VIDEO_HDR_BYTES
        + XorFecGroup::LENGTH_PREFIX_BYTES
        + profile.slice_data_payload_bytes;

    let mut packet_seq = 1u32;
    let mut total_wire_bytes = 0u64;
    let mut total_packets_processed = 0u64;
    let mut total_fec_recoveries = 0u64;
    let mut verified_checksum = 0u64;

    let (elapsed, hot_allocs) = measure_thread_allocs(|| {
        let start = Instant::now();

        for frame_id in 0..profile.frames_to_run {
            let capture_ts_us = u64::from(frame_id) * (1_000_000 / u64::from(profile.target_fps));

            for slice_idx in 0..profile.slices_per_frame {
                let group_id = (frame_id as u16)
                    .wrapping_mul(profile.slices_per_frame as u16)
                    .wrapping_add(slice_idx as u16);

                // 1. Acquire K data slots + 1 FEC parity slot from ArenaSlabPool.
                for slot_idx_out in &mut slot_indices[..total_pkts_per_slice] {
                    *slot_idx_out = pool.acquire().expect("arena slab has free slot");
                }

                // 2. Serialize OuterHeader + VideoPacketHeader + payload into each data PacketSlot.
                for (pkt_i, &slot_idx) in slot_indices[..profile.data_pkts_per_slice]
                    .iter()
                    .enumerate()
                {
                    let slot = pool.slot_mut(slot_idx).expect("valid slot");

                    let outer = OuterHeader {
                        channel_type: ChannelId::VideoStream as u8,
                        flags: (OuterFlags::ENCRYPTED | OuterFlags::DIR_H2C).bits(),
                        hdr_ext: 0,
                        session_id: 0x5A42_0101,
                        packet_seq,
                    };
                    packet_seq = packet_seq.wrapping_add(1);

                    let vhdr = VideoPacketHeader {
                        capture_ts_us,
                        frame_id,
                        group_id,
                        pkt_idx: pkt_i as u16,
                        data_cnt: profile.data_pkts_per_slice as u16,
                        fec_cnt: 1,
                        orig_len: profile.slice_data_payload_bytes as u16,
                        slice_idx: slice_idx as u8,
                        codec_flags: 0x02, // HEVC
                    };

                    write_outer_header(
                        &outer,
                        &mut slot.buf[SLOT_OUTER_HEADER_OFFSET..PACKET_HEADROOM_BYTES],
                    )
                    .expect("write outer header");
                    let payload_start = PACKET_HEADROOM_BYTES;
                    let vhdr_written = write_video_header(&vhdr, &mut slot.buf[payload_start..])
                        .expect("write video header");
                    debug_assert_eq!(vhdr_written, VIDEO_HDR_BYTES);

                    let data_start = payload_start + VIDEO_HDR_BYTES;
                    let data_end = data_start + profile.slice_data_payload_bytes;
                    slot.buf[data_start..data_end].copy_from_slice(&src_payload);
                    // Stamp unique per-packet marker byte so recovery verification is non-trivial.
                    slot.buf[data_start] =
                        ((frame_id as u8) ^ (slice_idx as u8)).wrapping_add(pkt_i as u8);
                    slot.payload_offset = PACKET_HEADROOM_BYTES as u16;
                    slot.payload_len = (VIDEO_HDR_BYTES + profile.slice_data_payload_bytes) as u16;
                    slot.total_wire_len = wire_bytes_per_data_pkt as u32;
                }

                // 3. Zero-copy borrow all K data payloads directly from ArenaSlabPool and encode XOR FEC parity.
                let fec_parity_len = {
                    let mut shard_refs: [&[u8]; MAX_DATA_PKTS_PER_SLICE] =
                        [&[]; MAX_DATA_PKTS_PER_SLICE];
                    for pkt_i in 0..profile.data_pkts_per_slice {
                        // SAFETY: `slot_indices[pkt_i]` are distinct, currently acquired slots on this
                        // thread; all writes to them completed in step 2 and no mutable references exist
                        // until all `shard_refs` are dropped at the end of this block.
                        let slot = unsafe { pool.slot_ref_shared(slot_indices[pkt_i]) }
                            .expect("acquired slot");
                        let data_start = PACKET_HEADROOM_BYTES + VIDEO_HDR_BYTES;
                        let data_end = data_start + profile.slice_data_payload_bytes;
                        shard_refs[pkt_i] = &slot.buf[data_start..data_end];
                    }
                    let parity_slice = fec_group
                        .encode(
                            &shard_refs[..profile.data_pkts_per_slice],
                            &mut fec_parity_scratch,
                        )
                        .expect("FEC encode ok");
                    parity_slice.len()
                };

                // 4. Write FEC parity packet into slot `slot_indices[K]`.
                {
                    let fec_slot = pool
                        .slot_mut(slot_indices[profile.data_pkts_per_slice])
                        .expect("valid fec slot");
                    let outer = OuterHeader {
                        channel_type: ChannelId::VideoStream as u8,
                        flags: (OuterFlags::ENCRYPTED | OuterFlags::DIR_H2C).bits(),
                        hdr_ext: 0,
                        session_id: 0x5A42_0101,
                        packet_seq,
                    };
                    packet_seq = packet_seq.wrapping_add(1);

                    let vhdr = VideoPacketHeader {
                        capture_ts_us,
                        frame_id,
                        group_id,
                        pkt_idx: profile.data_pkts_per_slice as u16,
                        data_cnt: profile.data_pkts_per_slice as u16,
                        fec_cnt: 1,
                        orig_len: fec_parity_len as u16,
                        slice_idx: slice_idx as u8,
                        codec_flags: 0x82, // HEVC + FEC parity flag
                    };
                    write_outer_header(
                        &outer,
                        &mut fec_slot.buf[SLOT_OUTER_HEADER_OFFSET..PACKET_HEADROOM_BYTES],
                    )
                    .expect("write fec outer header");
                    write_video_header(&vhdr, &mut fec_slot.buf[PACKET_HEADROOM_BYTES..])
                        .expect("write fec video header");
                    let fec_data_start = PACKET_HEADROOM_BYTES + VIDEO_HDR_BYTES;
                    fec_slot.buf[fec_data_start..fec_data_start + fec_parity_len]
                        .copy_from_slice(&fec_parity_scratch[..fec_parity_len]);
                    fec_slot.payload_offset = PACKET_HEADROOM_BYTES as u16;
                    fec_slot.payload_len = (VIDEO_HDR_BYTES + fec_parity_len) as u16;
                    fec_slot.total_wire_len = wire_bytes_per_fec_pkt as u32;
                }

                // 5. Receiver-side zero-copy header parse + simulated 1-packet drop & XOR FEC recovery.
                let dropped_pkt_idx = (frame_id as usize + slice_idx) % profile.data_pkts_per_slice;
                {
                    let mut present: [Option<&[u8]>; MAX_DATA_PKTS_PER_SLICE] =
                        [None; MAX_DATA_PKTS_PER_SLICE];
                    let mut expected_dropped_first_byte = 0u8;

                    for pkt_i in 0..profile.data_pkts_per_slice {
                        // SAFETY: All `slot_indices[..total_pkts_per_slice]` are exclusively owned,
                        // acquired slots with no concurrent mutable borrows during this read-only block.
                        let slot = unsafe { pool.slot_ref_shared(slot_indices[pkt_i]) }
                            .expect("acquired slot");
                        let wire = &slot.buf[SLOT_OUTER_HEADER_OFFSET
                            ..PACKET_HEADROOM_BYTES + usize::from(slot.payload_len)];
                        let (outer_ref, after_outer) =
                            ref_outer_header(wire).expect("zero-copy outer header parse");
                        let (vhdr_ref, payload_bytes) =
                            ref_video_header(after_outer).expect("zero-copy video header parse");
                        debug_assert_eq!(outer_ref.channel_type, ChannelId::VideoStream as u8);
                        debug_assert_eq!(vhdr_ref.frame_id, frame_id);

                        if pkt_i == dropped_pkt_idx {
                            expected_dropped_first_byte = payload_bytes[0];
                            present[pkt_i] = None;
                        } else {
                            present[pkt_i] = Some(payload_bytes);
                            verified_checksum =
                                verified_checksum.wrapping_add(u64::from(payload_bytes[0]));
                        }
                    }

                    // Parse FEC parity packet zero-copy.
                    // SAFETY: `slot_indices[K]` is exclusively owned and acquired with no mutable borrows.
                    let fec_slot =
                        unsafe { pool.slot_ref_shared(slot_indices[profile.data_pkts_per_slice]) }
                            .expect("acquired fec slot");
                    let fec_wire = &fec_slot.buf[SLOT_OUTER_HEADER_OFFSET
                        ..PACKET_HEADROOM_BYTES + usize::from(fec_slot.payload_len)];
                    let (_fec_outer, fec_after_outer) =
                        ref_outer_header(fec_wire).expect("zero-copy fec outer header");
                    let (_fec_vhdr, fec_parity_wire) =
                        ref_video_header(fec_after_outer).expect("zero-copy fec video header");

                    let (rec_idx, recovered) = XorFecGroup::recover_missing(
                        &present[..profile.data_pkts_per_slice],
                        fec_parity_wire,
                        &mut recovered_scratch,
                    )
                    .expect("FEC single-packet recovery must succeed");

                    assert_eq!(rec_idx, dropped_pkt_idx);
                    assert_eq!(recovered.len(), profile.slice_data_payload_bytes);
                    assert_eq!(recovered[0], expected_dropped_first_byte);
                    assert_eq!(&recovered[1..], &src_payload[1..]);
                    verified_checksum = verified_checksum.wrapping_add(u64::from(recovered[0]));
                    total_fec_recoveries += 1;
                }

                // 6. Release all slots back to ArenaSlabPool.
                for &slot_idx in &slot_indices[..total_pkts_per_slice] {
                    pool.release(slot_idx).expect("release ok");
                }

                total_packets_processed += total_pkts_per_slice as u64;
                total_wire_bytes += (profile.data_pkts_per_slice * wire_bytes_per_data_pkt
                    + wire_bytes_per_fec_pkt) as u64;
            }
        }

        start.elapsed()
    });
    let _ = black_box(verified_checksum);

    assert_eq!(
        hot_allocs, 0,
        "{}: protocol hot path must perform 0 heap allocations",
        profile.name
    );
    assert_eq!(pool.available(), ARENA_SLAB_SLOT_COUNT);
    assert_eq!(
        total_fec_recoveries,
        u64::from(profile.frames_to_run) * (profile.slices_per_frame as u64)
    );

    let elapsed_secs = elapsed.as_secs_f64();
    let ms_per_frame = (elapsed_secs * 1000.0) / f64::from(profile.frames_to_run);
    let achieved_fps = f64::from(profile.frames_to_run) / elapsed_secs;
    let ns_per_packet = (elapsed.as_nanos() as f64) / (total_packets_processed as f64);
    let throughput_gbps = (total_wire_bytes as f64 * 8.0) / elapsed_secs / 1_000_000_000.0;

    eprintln!(
        "[M4-T2 {}] frames={} pkts/frame={} elapsed={:.2}ms ms/frame={:.3}ms(budget<{:.2}ms) \
         achieved={:.0} fps throughput={:.2} Gbps ns/pkt={:.1} fec_recovered={} allocs=0",
        profile.name,
        profile.frames_to_run,
        total_pkts_per_frame,
        elapsed_secs * 1000.0,
        ms_per_frame,
        profile.frame_budget_ms,
        achieved_fps,
        throughput_gbps,
        ns_per_packet,
        total_fec_recoveries,
    );

    assert!(
        ms_per_frame < profile.frame_budget_ms,
        "{}: single-core protocol processing {:.3} ms/frame exceeded real-time budget {:.2} ms/frame",
        profile.name,
        ms_per_frame,
        profile.frame_budget_ms
    );
}

#[test]
fn bench_1080p_240hz_protocol_throughput_zero_alloc() {
    let _guard = BENCH_SERIAL_LOCK.lock().expect("lock poisoned");

    // 1080p@240Hz: 4 slices/frame x 5 data packets (1300 B payload) + 1 FEC/slice = 24 pkts/frame
    // (~26 KB/frame => ~50 Mbps stream), real-time frame interval budget = 4.16 ms/frame.
    let profile = StreamProfileBench {
        name: "1080p@240Hz",
        target_fps: 240,
        frames_to_run: 480,
        slices_per_frame: 4,
        data_pkts_per_slice: 5,
        slice_data_payload_bytes: 1_300,
        frame_budget_ms: 4.16,
    };
    run_video_protocol_pipeline_bench(&profile);
}

#[test]
fn bench_4k_144hz_protocol_throughput_zero_alloc() {
    let _guard = BENCH_SERIAL_LOCK.lock().expect("lock poisoned");

    // 4K@144Hz: 4 slices/frame x 20 data packets (1380 B payload + 24B VideoPacketHeader = 1404 B <= 1408 B MTU)
    // + 1 XOR FEC parity packet per slice = 84 pkts/frame (~110.4 KB/frame => ~127 Mbps stream),
    // real-time frame interval budget = 6.94 ms/frame.
    let profile = StreamProfileBench {
        name: "4K@144Hz",
        target_fps: 144,
        frames_to_run: 288,
        slices_per_frame: 4,
        data_pkts_per_slice: 20,
        slice_data_payload_bytes: 1_380,
        frame_budget_ms: 6.94,
    };
    run_video_protocol_pipeline_bench(&profile);
}
