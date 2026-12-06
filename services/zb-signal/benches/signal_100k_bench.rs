//! ZeroBound `zb-signal` 100,000-device standby memory, 45s heartbeat,
//! RFC 5780 STUN, zero-decrypt micro-relay, and auth rate-limiter benchmarks.
//!
//! Run via:
//!   `cargo test -p zb-signal --benches -- --nocapture`

#[allow(dead_code)]
#[path = "../src/registry.rs"]
mod registry;

#[allow(dead_code)]
#[path = "../src/stun.rs"]
mod stun;

#[allow(dead_code)]
#[path = "../src/relay.rs"]
mod relay;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::watch;
use zb_crypto::DeviceIdentity;
use zb_proto::{
    AEAD_TAG_BYTES, ChannelId, DeviceCode9, DeviceId, OuterFlags,
};

use crate::registry::{
    AuthRateLimiter, CandidateKind, DeviceRegistration, DeviceRegistry, EndpointCandidate,
    HEARTBEAT_INTERVAL_SECS, NatType, OnlineDeviceRecord, STALE_TIMEOUT_MS,
};
use crate::relay::{
    ForwardDecision, MicroRelayServer, OUTER_HEADER_LEN, RelayPeers, RelayTable,
    encode_relay_bind_frame, encode_relay_release_frame,
};
use crate::stun::{
    DualPortStunServer, encode_binding_request, encode_binding_response, parse_binding_request,
    parse_binding_response,
};

// ============================================================================
// Byte-Exact Live Heap Accounting Allocator (zero external dependencies)
// ============================================================================

struct CountingAlloc;

static LIVE_HEAP_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_HEAP_BYTES: AtomicUsize = AtomicUsize::new(0);
static THREAD_TRACKING_ENABLED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static TRACK_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOC_OPS: Cell<usize> = const { Cell::new(0) };
}

#[inline]
fn record_alloc(size: usize) {
    if THREAD_TRACKING_ENABLED.load(Ordering::Relaxed) {
        let _ = TRACK_THIS_THREAD.try_with(|active| {
            if active.get() {
                let _ = THREAD_ALLOC_OPS.try_with(|ops| ops.set(ops.get().saturating_add(1)));
            }
        });
    }
    let cur = LIVE_HEAP_BYTES.fetch_add(size, Ordering::Relaxed) + size;
    let mut peak = PEAK_HEAP_BYTES.load(Ordering::Relaxed);
    while cur > peak {
        match PEAK_HEAP_BYTES.compare_exchange_weak(
            peak,
            cur,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => peak = actual,
        }
    }
}

#[inline]
fn record_dealloc(size: usize) {
    let _ = LIVE_HEAP_BYTES.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
        Some(cur.saturating_sub(size))
    });
}

// SAFETY: `CountingAlloc` delegates every allocation, deallocation, zeroed allocation,
// and reallocation directly to `std::alloc::System` without altering alignment, size,
// or pointer provenance. The atomic counters only observe byte counts.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Caller upholds `GlobalAlloc::alloc` layout invariants; forwarded verbatim to `System`.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_dealloc(layout.size());
        // SAFETY: Caller guarantees `ptr` was allocated by this allocator with `layout`.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed` layout invariants; forwarded to `System`.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: Caller guarantees `ptr` was allocated with `layout` and `new_size` is valid.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                record_alloc(new_size - layout.size());
            } else {
                record_dealloc(layout.size() - new_size);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

/// Serializes heap-accounting sections across parallel test threads for clean delta readings.
static BENCH_SERIAL: Mutex<()> = Mutex::new(());

#[inline]
fn live_heap_bytes() -> usize {
    LIVE_HEAP_BYTES.load(Ordering::Acquire)
}

#[inline]
fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

#[inline]
fn deterministic_device_id(idx: u32) -> DeviceId {
    let mut raw = [0u8; 16];
    raw[0..4].copy_from_slice(&idx.to_le_bytes());
    raw[4..8].copy_from_slice(&(idx.wrapping_mul(0x9E37_79B9)).to_le_bytes());
    raw[8..12].copy_from_slice(&(idx ^ 0xA5A5_5A5A).to_le_bytes());
    raw[12..16].copy_from_slice(&0x5A42_0001u32.to_le_bytes());
    DeviceId(raw)
}

#[inline]
fn build_encrypted_datagram(session_id: u32, seq: u32, payload_len: usize) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(OUTER_HEADER_LEN + payload_len + AEAD_TAG_BYTES);
    pkt.push(ChannelId::VideoStream as u8);
    pkt.push(OuterFlags::ENCRYPTED.bits());
    pkt.extend_from_slice(&0u16.to_le_bytes());
    pkt.extend_from_slice(&session_id.to_le_bytes());
    pkt.extend_from_slice(&seq.to_le_bytes());
    pkt.resize(OUTER_HEADER_LEN + payload_len, 0x5Au8);
    // Opaque 16-byte AEAD tag (relay never inspects or decrypts it).
    pkt.extend_from_slice(&[0xA5u8; AEAD_TAG_BYTES]);
    pkt
}

// ============================================================================
// Benchmark 1: 100,000 Standby Devices Memory, Lookup P99, 45s Heartbeat & Eviction
// ============================================================================

#[test]
fn bench_100k_standby_registry_memory_and_45s_heartbeat() {
    const DEVICE_COUNT: usize = 100_000;
    const LOOKUP_SAMPLES: usize = 10_000;
    const SILENT_EVICT_COUNT: usize = 10_000;
    const MAX_ALLOWED_HEAP_BYTES: usize = 400 * 1024 * 1024; // AGENTS.md §2.3 hard redline (< 400 MB)

    let _guard = BENCH_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let base_ms = 1_700_000_000_000u64;
    let heap_before = live_heap_bytes();
    let registry = DeviceRegistry::new();

    // 1. Register 100,000 realistic standby devices staggered across a 45s heartbeat window.
    let reg_start = Instant::now();
    for i in 0..DEVICE_COUNT {
        let idx = i as u32;
        let code = DeviceCode9(100_000_000 + idx);
        let device_id = deterministic_device_id(idx);
        let nat_type = match i & 3 {
            0 => NatType::FullCone,
            1 => NatType::AddressRestrictedCone,
            2 => NatType::PortRestrictedCone,
            _ => NatType::Symmetric,
        };
        let port_delta = if nat_type == NatType::Symmetric {
            Some(((i % 8) as i16) + 1)
        } else {
            None
        };
        let account_id = if i.is_multiple_of(2) {
            Some(format!("acct-{:05}", i / 4))
        } else {
            None
        };
        let lan_ip = Ipv4Addr::new(192, 168, ((i >> 8) & 0xFF) as u8, (i & 0xFF) as u8);
        let wan_ip = Ipv4Addr::new(
            198,
            51,
            ((i >> 8) & 0xFF) as u8,
            ((i & 0xFF) as u8).max(1),
        );
        let port = 47_990u16.wrapping_add((i % 20) as u16);

        let req = DeviceRegistration {
            identity: DeviceIdentity {
                device_id,
                ed25519_public: [(idx & 0xFF) as u8; 32],
                x25519_public: [((idx >> 8) & 0xFF) as u8; 32],
            },
            account_id,
            device_name: format!("zb-host-{idx:06}"),
            nat_type,
            port_delta,
            candidates: vec![
                EndpointCandidate {
                    addr: SocketAddr::V4(SocketAddrV4::new(lan_ip, port)),
                    kind: CandidateKind::Lan,
                    priority: 100,
                },
                EndpointCandidate {
                    addr: SocketAddr::V4(SocketAddrV4::new(wan_ip, 20_000 + (i % 40_000) as u16)),
                    kind: CandidateKind::StunReflexive,
                    priority: 60,
                },
            ],
            measured_rtt_ms: 12 + (i % 40) as u32,
            preferred_code: Some(code),
        };

        let ts_ms = base_ms + ((i as u64) % HEARTBEAT_INTERVAL_SECS) * 1000;
        let rec = registry
            .register_at(req, ts_ms)
            .expect("100k device registration must succeed");
        debug_assert_eq!(rec.device_code, code.0);
    }
    let reg_elapsed = reg_start.elapsed();
    let heap_after_reg = live_heap_bytes();
    let heap_delta_bytes = heap_after_reg.saturating_sub(heap_before);
    let heap_delta_mib = heap_delta_bytes as f64 / (1024.0 * 1024.0);
    let bytes_per_device = heap_delta_bytes as f64 / DEVICE_COUNT as f64;
    let record_struct_bytes = std::mem::size_of::<OnlineDeviceRecord>();

    assert_eq!(registry.online_count(), DEVICE_COUNT);
    assert!(
        heap_delta_bytes < MAX_ALLOWED_HEAP_BYTES,
        "100k standby registry heap ({heap_delta_mib:.2} MiB) exceeded 400 MiB SLA ceiling"
    );

    // 2. Random 9-digit code lookup latency (P50 / P95 / P99).
    let mut lookup_lat_ns = Vec::with_capacity(LOOKUP_SAMPLES);
    let mut prng_state: u64 = 0xD1B5_4A32_D192_ED03;
    for _ in 0..LOOKUP_SAMPLES {
        // SplitMix64 step for deterministic uniform sampling across [0, 100_000).
        prng_state = prng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = prng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let target_idx = ((z ^ (z >> 31)) as usize) % DEVICE_COUNT;
        let target_code = DeviceCode9(100_000_000 + target_idx as u32);

        let t0 = Instant::now();
        let rec = registry
            .lookup_by_code(target_code)
            .expect("registered 9-digit device code must resolve");
        let dt_ns = t0.elapsed().as_nanos() as u64;
        assert_eq!(rec.device_code, target_code.0);
        lookup_lat_ns.push(dt_ns);
    }
    lookup_lat_ns.sort_unstable();
    let lookup_p50_us = percentile_us(&lookup_lat_ns, 0.50);
    let lookup_p95_us = percentile_us(&lookup_lat_ns, 0.95);
    let lookup_p99_us = percentile_us(&lookup_lat_ns, 0.99);
    assert!(
        lookup_p99_us < 2_000.0,
        "lookup_by_code P99 latency too high: {lookup_p99_us:.2} us"
    );

    // 3. Batch 45-second standby heartbeat refresh across all 100,000 devices.
    let hb_round1_ms = base_ms + HEARTBEAT_INTERVAL_SECS * 1000;
    let hb_start = Instant::now();
    for i in 0..DEVICE_COUNT {
        let code = DeviceCode9(100_000_000 + i as u32);
        let ts_ms = hb_round1_ms + ((i as u64) % HEARTBEAT_INTERVAL_SECS) * 1000;
        registry
            .heartbeat_by_code_at(code, ts_ms)
            .expect("45s standby heartbeat must succeed");
    }
    let hb_elapsed = hb_start.elapsed();
    let hb_ops_per_sec = DEVICE_COUNT as f64 / hb_elapsed.as_secs_f64();

    // 4. Timing-wheel stale eviction: refresh 90,000 devices, let 10,000 go silent > 110s.
    let hb_round2_ms = hb_round1_ms + HEARTBEAT_INTERVAL_SECS * 1000;
    for i in SILENT_EVICT_COUNT..DEVICE_COUNT {
        let code = DeviceCode9(100_000_000 + i as u32);
        registry
            .heartbeat_by_code_at(code, hb_round2_ms)
            .expect("active device heartbeat must succeed");
    }

    // Advance past STALE_TIMEOUT_MS relative to round 1 (including max 44s stagger),
    // while keeping round 2 devices strictly within STALE_TIMEOUT_MS.
    let partial_evict_ms = hb_round1_ms + 44_000 + STALE_TIMEOUT_MS + 1_000;
    assert!(
        partial_evict_ms.saturating_sub(hb_round2_ms) <= STALE_TIMEOUT_MS,
        "round 2 devices must remain fresh during partial eviction"
    );
    let evict_partial_start = Instant::now();
    let evicted_partial = registry.evict_stale(partial_evict_ms);
    let evict_partial_elapsed = evict_partial_start.elapsed();
    assert_eq!(evicted_partial.len(), SILENT_EVICT_COUNT);
    assert_eq!(registry.online_count(), DEVICE_COUNT - SILENT_EVICT_COUNT);

    // Advance past STALE_TIMEOUT_MS for the remaining 90,000 devices.
    let full_evict_ms = hb_round2_ms + STALE_TIMEOUT_MS + 5_000;
    let evict_full_start = Instant::now();
    let evicted_rest = registry.evict_stale(full_evict_ms);
    let evict_full_elapsed = evict_full_start.elapsed();
    assert_eq!(evicted_rest.len(), DEVICE_COUNT - SILENT_EVICT_COUNT);
    assert_eq!(registry.online_count(), 0);

    let reg_ops_per_sec = DEVICE_COUNT as f64 / reg_elapsed.as_secs_f64();
    eprintln!(
        "\n[bench_100k_standby_registry]\n\
         - devices registered : {DEVICE_COUNT} in {:.2} ms ({reg_ops_per_sec:.0} ops/s)\n\
         - exact heap delta   : {heap_delta_mib:.2} MiB ({bytes_per_device:.1} B/device, struct={record_struct_bytes} B, SLA < 400 MiB)\n\
         - lookup_by_code     : P50={lookup_p50_us:.2} us, P95={lookup_p95_us:.2} us, P99={lookup_p99_us:.2} us\n\
         - 45s heartbeat 100k : {:.2} ms ({hb_ops_per_sec:.0} beats/s)\n\
         - wheel evict 10k    : {:.2} ms | wheel evict 90k: {:.2} ms\n",
        reg_elapsed.as_secs_f64() * 1000.0,
        hb_elapsed.as_secs_f64() * 1000.0,
        evict_partial_elapsed.as_secs_f64() * 1000.0,
        evict_full_elapsed.as_secs_f64() * 1000.0,
    );
}

// ============================================================================
// Benchmark 2: RFC 5780 STUN, Zero-Decrypt Relay Forwarding & Auth Rate Limiter
// ============================================================================

#[tokio::test]
async fn bench_relay_zero_decrypt_forwarding_and_rate_limiter() {
    const STUN_ITERS: usize = 50_000;
    const RELAY_SESSIONS: usize = 1_000;
    const RELAY_PACKETS: usize = 200_000;
    const DATAGRAM_PAYLOAD_LEN: usize = 1_172; // 12B OuterHdr + 1172B Ciphertext + 16B Tag = 1200B MTU
    const RATE_LIMIT_CAP: usize = 512;
    const FLOOD_DISTINCT_KEYS: usize = 2_000;

    // --- Section A: Synchronous hot-path benchmarks under heap-accounting lock ---
    let (
        stun_elapsed,
        stun_p99_us,
        relay_elapsed,
        relay_p99_us,
        total_wire_bytes,
        rl_elapsed,
        rl_p99_us,
        rl_heap_kib,
        rl_final_entries,
    ) = {
        let _guard = BENCH_SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // 1. Zero-allocation RFC 5780 STUN codec hot-path throughput.
        let mapped = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 77), 54_321));
        let origin = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 1), 3478));
        let other = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 1), 3479));
        let mut req_buf = [0u8; 64];
        let mut resp_buf = [0u8; 128];
        let mut stun_lat_ns = Vec::with_capacity(STUN_ITERS);

        // Pre-size latency vector before per-thread zero-alloc measurement.
        THREAD_ALLOC_OPS.with(|ops| ops.set(0));
        TRACK_THIS_THREAD.with(|active| active.set(true));
        THREAD_TRACKING_ENABLED.store(true, Ordering::Release);
        let stun_start = Instant::now();
        for i in 0..STUN_ITERS {
            let mut tx_id = [0u8; 12];
            tx_id[0..8].copy_from_slice(&(i as u64).to_le_bytes());

            let t0 = Instant::now();
            let req_len = encode_binding_request(&tx_id, false, (i & 1) == 1, &mut req_buf)
                .expect("encode STUN request");
            let parsed = parse_binding_request(&req_buf[..req_len]).expect("parse STUN request");
            let resp_len = encode_binding_response(
                &parsed.transaction_id,
                mapped,
                origin,
                Some(other),
                &mut resp_buf,
            )
            .expect("encode STUN response");
            let dt_ns = t0.elapsed().as_nanos() as u64;
            debug_assert!(resp_len >= 44);
            stun_lat_ns.push(dt_ns);
        }
        let stun_elapsed = stun_start.elapsed();
        THREAD_TRACKING_ENABLED.store(false, Ordering::Release);
        TRACK_THIS_THREAD.with(|active| active.set(false));
        let stun_alloc_ops = THREAD_ALLOC_OPS.with(|ops| ops.get());
        assert_eq!(
            stun_alloc_ops, 0,
            "RFC 5780 STUN parse/encode hot path must perform 0 heap allocations"
        );
        stun_lat_ns.sort_unstable();
        let stun_p99_us = percentile_us(&stun_lat_ns, 0.99);

        // 2. Zero-decrypt RelayTable allocation, ZBRB bind, blind forwarding & ZBRU release.
        let table = RelayTable::new();
        let now_ms = 1_700_000_000_000u64;
        let mut session_meta = Vec::with_capacity(RELAY_SESSIONS);

        for i in 0..RELAY_SESSIONS {
            let sid = (i as u32) + 1;
            let owner_a = deterministic_device_id(sid * 2);
            let owner_b = deterministic_device_id(sid * 2 + 1);
            let addr_a = SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::new(10, 10, (i >> 8) as u8, (i & 0xFF) as u8),
                30_000 + (i as u16),
            ));
            let addr_b = SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::new(10, 20, (i >> 8) as u8, (i & 0xFF) as u8),
                40_000 + (i as u16),
            ));

            // Use a high rate cap so we measure raw blind routing throughput without drops.
            let alloc = table
                .allocate(
                    sid,
                    RelayPeers {
                        owner_a,
                        owner_b,
                        addr_a: None,
                        addr_b: None,
                    },
                    300,
                    1_000_000_000, // 1 GB/s per session for saturation throughput bench
                    now_ms,
                )
                .expect("allocate relay binding");

            let bind_a = encode_relay_bind_frame(sid, 0, &alloc.bind_token_a);
            let bind_b = encode_relay_bind_frame(sid, 1, &alloc.bind_token_b);
            assert_eq!(
                table.route_datagram(&bind_a, addr_a, now_ms + 1),
                ForwardDecision::SendBindAck {
                    to: addr_a,
                    session_id: sid,
                    role: 0,
                }
            );
            assert_eq!(
                table.route_datagram(&bind_b, addr_b, now_ms + 1),
                ForwardDecision::SendBindAck {
                    to: addr_b,
                    session_id: sid,
                    role: 1,
                }
            );

            session_meta.push((sid, addr_a, addr_b, alloc.bind_token_a));
        }
        assert_eq!(table.active_session_count(), RELAY_SESSIONS);

        // Pre-build a 1200-byte encrypted datagram template per session.
        let datagrams: Vec<Vec<u8>> = session_meta
            .iter()
            .map(|(sid, _, _, _)| build_encrypted_datagram(*sid, 1, DATAGRAM_PAYLOAD_LEN))
            .collect();
        let dgram_len = datagrams[0].len();
        assert_eq!(dgram_len, 1200);

        let mut relay_lat_ns = Vec::with_capacity(RELAY_PACKETS);
        let relay_start = Instant::now();
        for pkt_idx in 0..RELAY_PACKETS {
            let s_idx = pkt_idx % RELAY_SESSIONS;
            let (_, addr_a, addr_b, _) = session_meta[s_idx];
            let (src, expected_dst) = if (pkt_idx & 1) == 0 {
                (addr_a, addr_b)
            } else {
                (addr_b, addr_a)
            };
            let t0 = Instant::now();
            let decision = table.route_datagram(&datagrams[s_idx], src, now_ms + 10);
            let dt_ns = t0.elapsed().as_nanos() as u64;
            assert_eq!(decision, ForwardDecision::ForwardTo(expected_dst));
            relay_lat_ns.push(dt_ns);
        }
        let relay_elapsed = relay_start.elapsed();
        relay_lat_ns.sort_unstable();
        let relay_p99_us = percentile_us(&relay_lat_ns, 0.99);

        let metrics = table.metrics();
        let total_wire_bytes = (RELAY_PACKETS as u64) * (dgram_len as u64);
        assert_eq!(
            metrics.packets_forwarded.load(Ordering::Relaxed),
            RELAY_PACKETS as u64
        );
        assert_eq!(
            metrics.bytes_forwarded.load(Ordering::Relaxed),
            total_wire_bytes
        );

        // Release all 1,000 sessions via authenticated ZBRU frames (0-RTT P2P upgrade).
        for (sid, addr_a, _, token_a) in &session_meta {
            let rel = encode_relay_release_frame(*sid, 0, token_a);
            assert_eq!(
                table.route_datagram(&rel, *addr_a, now_ms + 20),
                ForwardDecision::SendReleaseAck {
                    to: *addr_a,
                    session_id: *sid,
                    role: 0,
                }
            );
        }
        assert_eq!(table.active_session_count(), 0);

        // 3. AuthRateLimiter under high-frequency brute-force flood (memory ceiling + P99).
        let heap_before_rl = live_heap_bytes();
        let limiter = AuthRateLimiter::with_limits(10.0, 2.0, 10_000, RATE_LIMIT_CAP);
        let mut rl_lat_ns = Vec::with_capacity(FLOOD_DISTINCT_KEYS);
        let rl_start = Instant::now();
        for i in 0..FLOOD_DISTINCT_KEYS {
            let ip = IpAddr::V4(Ipv4Addr::new(
                100,
                64,
                ((i >> 8) & 0xFF) as u8,
                (i & 0xFF) as u8,
            ));
            let fp = format!("attacker-fp-{i:06}");
            // Advance simulated time every 256 attackers so both idle-TTL eviction
            // and hard-cap `evict_oldest_to_cap` paths are exercised thoroughly.
            let ts = now_ms + ((i / 256) as u64) * 5_000;

            let t0 = Instant::now();
            let _ = limiter.check_allowed(ip, &fp, ts);
            let _ = limiter.record_pin_failure(ip, &fp, ts);
            let dt_ns = t0.elapsed().as_nanos() as u64;
            rl_lat_ns.push(dt_ns);

            // Hard memory ceiling invariant: never exceed RATE_LIMIT_CAP tracked entries.
            assert!(
                limiter.tracked_entries() <= RATE_LIMIT_CAP,
                "AuthRateLimiter exceeded hard entry cap ({} > {RATE_LIMIT_CAP})",
                limiter.tracked_entries()
            );
        }
        let rl_elapsed = rl_start.elapsed();
        let heap_after_rl = live_heap_bytes();
        let rl_heap_kib = heap_after_rl.saturating_sub(heap_before_rl) as f64 / 1024.0;
        let rl_final_entries = limiter.tracked_entries();
        rl_lat_ns.sort_unstable();
        let rl_p99_us = percentile_us(&rl_lat_ns, 0.99);

        (
            stun_elapsed,
            stun_p99_us,
            relay_elapsed,
            relay_p99_us,
            total_wire_bytes,
            rl_elapsed,
            rl_p99_us,
            rl_heap_kib,
            rl_final_entries,
        )
    };

    // --- Section B: Live async loopback DualPortStunServer + MicroRelayServer smoke ---
    let stun_srv = DualPortStunServer::bind(
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
    )
    .expect("bind loopback STUN");
    let stun_a = stun_srv.addr_a();
    let stun_b = stun_srv.addr_b();

    let live_table = Arc::new(RelayTable::new());
    let relay_srv = MicroRelayServer::bind(
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
        Arc::clone(&live_table),
    )
    .expect("bind loopback relay");
    let relay_addr = relay_srv.local_addr();

    let (sd_tx, sd_rx) = watch::channel(false);
    let stun_task = tokio::spawn(stun_srv.run(sd_rx.clone()));
    let relay_task = tokio::spawn(relay_srv.run(sd_rx));

    // Verify live STUN Change-Port roundtrip.
    let probe_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind probe");
    let mut req = [0u8; 64];
    let tx_id = [0x42u8; 12];
    let n = encode_binding_request(&tx_id, false, true, &mut req).expect("encode req");
    probe_sock.send_to(&req[..n], stun_a).await.expect("send stun");
    let mut rx = [0u8; 256];
    let (rn, from) = tokio::time::timeout(Duration::from_secs(2), probe_sock.recv_from(&mut rx))
        .await
        .expect("stun timeout")
        .expect("stun recv");
    assert_eq!(from, stun_b);
    let resp = parse_binding_response(&rx[..rn]).expect("parse stun resp");
    assert_eq!(resp.transaction_id, tx_id);

    // Verify live zero-decrypt UDP relay forwarding verbatim.
    let peer_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind peer_a");
    let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind peer_b");
    let now_live = crate::registry::current_unix_ms();
    live_table
        .allocate(
            0x0007_7777,
            RelayPeers {
                owner_a: deterministic_device_id(1),
                owner_b: deterministic_device_id(2),
                addr_a: Some(peer_a.local_addr().expect("addr_a")),
                addr_b: Some(peer_b.local_addr().expect("addr_b")),
            },
            60,
            10_000_000,
            now_live,
        )
        .expect("allocate live relay");

    let opaque = build_encrypted_datagram(0x0007_7777, 7, 128);
    peer_a.send_to(&opaque, relay_addr).await.expect("send relay");
    let (fn_len, _) = tokio::time::timeout(Duration::from_secs(2), peer_b.recv_from(&mut rx))
        .await
        .expect("relay timeout")
        .expect("relay recv");
    assert_eq!(
        &rx[..fn_len],
        opaque.as_slice(),
        "micro-relay must forward encrypted AEAD datagram verbatim without touching ciphertext"
    );

    let _ = sd_tx.send(true);
    let _ = stun_task.await;
    let _ = relay_task.await;

    let stun_pps = STUN_ITERS as f64 / stun_elapsed.as_secs_f64();
    let relay_pps = RELAY_PACKETS as f64 / relay_elapsed.as_secs_f64();
    let relay_gbps = (total_wire_bytes as f64 * 8.0) / relay_elapsed.as_secs_f64() / 1e9;
    let rl_ops = FLOOD_DISTINCT_KEYS as f64 / rl_elapsed.as_secs_f64();

    eprintln!(
        "\n[bench_relay_zero_decrypt_and_rate_limiter]\n\
         - STUN RFC 5780 codec : {STUN_ITERS} ops in {:.2} ms ({stun_pps:.0} pkt/s, P99={stun_p99_us:.2} us, 0 B heap)\n\
         - Relay blind routing : {RELAY_PACKETS} x 1200B in {:.2} ms ({relay_pps:.0} pkt/s, {relay_gbps:.2} Gbps eq, P99={relay_p99_us:.2} us)\n\
         - AuthRateLimiter     : {FLOOD_DISTINCT_KEYS} spoofed keys in {:.2} ms ({rl_ops:.0} ops/s, P99={rl_p99_us:.2} us, entries={rl_final_entries}/{RATE_LIMIT_CAP}, heap={rl_heap_kib:.1} KiB)\n",
        stun_elapsed.as_secs_f64() * 1000.0,
        relay_elapsed.as_secs_f64() * 1000.0,
        rl_elapsed.as_secs_f64() * 1000.0,
    );
}
