//! M4-T2: Hamming(7,4)/SECDED(8,4) 4x16 Microsecond Barcode Latency Bench & 10,000-Frame Histogram.
//!
//! Uses standard Rust `#[test]` harness (no external `criterion` dependency).
//! Verifies:
//! 1. Standard Hamming(7,4) + extended overall parity SECDED Hamming(8,4):
//!    100% single-bit error correction and 100% double-bit error detection (0 false decodes).
//! 2. 4x16 (64-cell = 8-byte = 8x Hamming(8,4) codewords -> 32-bit payload) binary barcode
//!    rendering onto an NV12 Y-plane buffer, lossy H.264/HEVC/AV1 noise + deblocking blur
//!    simulation, center-region mean binarization, and error-correcting decode.
//! 3. 10,000-frame P50 / P90 / P99 / P99.9 latency histogram & 7-stage pipeline budget gates
//!    aligned with `AGENTS.md §2.1` (1080p@60 Wired, 1080p@144 Wi-Fi 6, 4K@144 Wired).
//! 4. Strictly zero dynamic heap allocations on the 10,000-frame encode/render/sample/decode hot path.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::sync::Mutex;
use std::time::Instant;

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
// 2. Standard Hamming(7,4) + Extended Parity SECDED Hamming(8,4) Codec
// ============================================================================

/// Result of decoding an 8-bit SECDED Hamming(8,4) codeword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HammingDecodeResult {
    /// Zero bit errors detected.
    Clean(u8),
    /// Single-bit error detected and corrected (`flipped_bit` in `0..=7`).
    Corrected { nibble: u8, flipped_bit: u8 },
    /// Uncorrectable double-bit error detected; caller must reject this frame.
    DoubleBitError,
}

/// Encodes a 4-bit nibble (`0..=15`) into an 8-bit SECDED Hamming(8,4) codeword:
/// - Bit 0 (pos 1): `p1 = d0 ^ d1 ^ d3`
/// - Bit 1 (pos 2): `p2 = d0 ^ d2 ^ d3`
/// - Bit 2 (pos 3): `d0`
/// - Bit 3 (pos 4): `p4 = d1 ^ d2 ^ d3`
/// - Bit 4 (pos 5): `d1`
/// - Bit 5 (pos 6): `d2`
/// - Bit 6 (pos 7): `d3`
/// - Bit 7 (overall even parity): XOR of bits `0..=6`
#[inline]
const fn hamming84_encode(nibble: u8) -> u8 {
    let d0 = nibble & 1;
    let d1 = (nibble >> 1) & 1;
    let d2 = (nibble >> 2) & 1;
    let d3 = (nibble >> 3) & 1;

    let p1 = d0 ^ d1 ^ d3;
    let p2 = d0 ^ d2 ^ d3;
    let p4 = d1 ^ d2 ^ d3;

    let h7 = p1 | (p2 << 1) | (d0 << 2) | (p4 << 3) | (d1 << 4) | (d2 << 5) | (d3 << 6);
    let overall_parity = (h7.count_ones() as u8) & 1;
    h7 | (overall_parity << 7)
}

/// Decodes an 8-bit SECDED Hamming(8,4) codeword with 1-bit correction and 2-bit detection.
#[inline]
const fn hamming84_decode(codeword: u8) -> HammingDecodeResult {
    let b0 = codeword & 1;
    let b1 = (codeword >> 1) & 1;
    let b2 = (codeword >> 2) & 1;
    let b3 = (codeword >> 3) & 1;
    let b4 = (codeword >> 4) & 1;
    let b5 = (codeword >> 5) & 1;
    let b6 = (codeword >> 6) & 1;

    let s1 = b0 ^ b2 ^ b4 ^ b6;
    let s2 = b1 ^ b2 ^ b5 ^ b6;
    let s4 = b3 ^ b4 ^ b5 ^ b6;
    let syndrome = s1 | (s2 << 1) | (s4 << 2);
    let overall_odd = (codeword.count_ones() & 1) != 0;

    match (syndrome, overall_odd) {
        (0, false) => HammingDecodeResult::Clean(extract_nibble(codeword)),
        (0, true) => HammingDecodeResult::Corrected {
            nibble: extract_nibble(codeword),
            flipped_bit: 7,
        },
        (s, true) => {
            let flipped_bit = s - 1;
            let corrected = codeword ^ (1u8 << flipped_bit);
            HammingDecodeResult::Corrected {
                nibble: extract_nibble(corrected),
                flipped_bit,
            }
        }
        (_, false) => HammingDecodeResult::DoubleBitError,
    }
}

#[inline]
const fn extract_nibble(codeword: u8) -> u8 {
    let d0 = (codeword >> 2) & 1;
    let d1 = (codeword >> 4) & 1;
    let d2 = (codeword >> 5) & 1;
    let d3 = (codeword >> 6) & 1;
    d0 | (d1 << 1) | (d2 << 2) | (d3 << 3)
}

// ============================================================================
// 3. 4x16 (64-Cell) Binary Microsecond Barcode Renderer & Sampler
// ============================================================================

const BARCODE_ROWS: usize = 4;
const BARCODE_COLS: usize = 16;
const BARCODE_CELLS: usize = BARCODE_ROWS * BARCODE_COLS; // 64 cells = 8 codewords
const BARCODE_CODEWORDS: usize = 8;

/// BT.709 Limited Range NV12 Y-plane high-contrast black/white levels.
const NV12_Y_BLACK: u8 = 16;
const NV12_Y_WHITE: u8 = 235;
const NV12_Y_THRESHOLD: u32 = ((NV12_Y_BLACK as u32) + (NV12_Y_WHITE as u32)) / 2;

/// Encodes a 32-bit microsecond timestamp / payload into 8 SECDED Hamming(8,4) codewords.
#[inline]
const fn encode_barcode_u32(payload: u32) -> [u8; BARCODE_CODEWORDS] {
    [
        hamming84_encode((payload & 0x0F) as u8),
        hamming84_encode(((payload >> 4) & 0x0F) as u8),
        hamming84_encode(((payload >> 8) & 0x0F) as u8),
        hamming84_encode(((payload >> 12) & 0x0F) as u8),
        hamming84_encode(((payload >> 16) & 0x0F) as u8),
        hamming84_encode(((payload >> 20) & 0x0F) as u8),
        hamming84_encode(((payload >> 24) & 0x0F) as u8),
        hamming84_encode(((payload >> 28) & 0x0F) as u8),
    ]
}

/// Decodes 8 SECDED Hamming(8,4) codewords back into `(payload_u32, corrected_bits)`.
/// Returns `None` if any codeword exhibits an uncorrectable double-bit error.
#[inline]
const fn decode_barcode_u32(codewords: &[u8; BARCODE_CODEWORDS]) -> Option<(u32, u32)> {
    let mut value = 0u32;
    let mut corrected_bits = 0u32;
    let mut idx = 0usize;
    while idx < BARCODE_CODEWORDS {
        match hamming84_decode(codewords[idx]) {
            HammingDecodeResult::Clean(nibble) => {
                value |= (nibble as u32) << (idx * 4);
            }
            HammingDecodeResult::Corrected { nibble, .. } => {
                value |= (nibble as u32) << (idx * 4);
                corrected_bits += 1;
            }
            HammingDecodeResult::DoubleBitError => return None,
        }
        idx += 1;
    }
    Some((value, corrected_bits))
}

/// Computes an 8-bit CRC (poly `0x07`) over a 24-bit timestamp/sequence value.
#[inline]
const fn crc8_24bit(val24: u32) -> u8 {
    let bytes = [
        (val24 & 0xFF) as u8,
        ((val24 >> 8) & 0xFF) as u8,
        ((val24 >> 16) & 0xFF) as u8,
    ];
    let mut crc = 0u8;
    let mut i = 0usize;
    while i < 3 {
        crc ^= bytes[i];
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ 0x07;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        i += 1;
    }
    crc
}

/// Packs a 24-bit microsecond timestamp / sequence with an 8-bit CRC into 32 bits.
#[inline]
const fn pack_checked_ts24(ts24: u32) -> u32 {
    let masked = ts24 & 0x00FF_FFFF;
    masked | ((crc8_24bit(masked) as u32) << 24)
}

/// Unpacks and verifies a 24-bit timestamp + 8-bit CRC payload.
#[inline]
const fn unpack_checked_ts24(word: u32) -> Option<u32> {
    let ts24 = word & 0x00FF_FFFF;
    let expected = (word >> 24) as u8;
    if crc8_24bit(ts24) == expected {
        Some(ts24)
    } else {
        None
    }
}

/// Pre-allocated NV12 Y-plane region buffer (zero allocations during hot-path render/sample).
struct Nv12LumaPlane {
    stride: usize,
    cell_px: usize,
    y_data: Vec<u8>,
    scratch_blur: Vec<u8>,
}

impl Nv12LumaPlane {
    fn new(width: usize, height: usize, cell_px: usize) -> Self {
        assert!(width >= BARCODE_COLS * cell_px);
        assert!(height >= BARCODE_ROWS * cell_px);
        assert!(cell_px >= 4);
        let stride = width;
        Self {
            stride,
            cell_px,
            y_data: vec![NV12_Y_BLACK; stride * height],
            scratch_blur: vec![NV12_Y_BLACK; stride * height],
        }
    }

    /// Draws the 4x16 binary barcode in the top-left corner of the Y plane.
    #[inline]
    fn draw_barcode(&mut self, codewords: &[u8; BARCODE_CODEWORDS]) {
        let cell_px = self.cell_px;
        let stride = self.stride;

        for row in 0..BARCODE_ROWS {
            let y_base = row * cell_px;
            for col in 0..BARCODE_COLS {
                let bit_idx = row * BARCODE_COLS + col;
                let cw_idx = bit_idx >> 3;
                let cw_bit = bit_idx & 7;
                let is_one = ((codewords[cw_idx] >> cw_bit) & 1) != 0;
                let luma = if is_one { NV12_Y_WHITE } else { NV12_Y_BLACK };

                let x_base = col * cell_px;
                for dy in 0..cell_px {
                    let row_start = (y_base + dy) * stride + x_base;
                    self.y_data[row_start..row_start + cell_px].fill(luma);
                }
            }
        }
    }

    /// Flips all pixels of a single barcode cell `(0..64)` to simulate severe macroblock corruption.
    #[inline]
    fn corrupt_cell(&mut self, cell_idx: usize) {
        debug_assert!(cell_idx < BARCODE_CELLS);
        let row = cell_idx / BARCODE_COLS;
        let col = cell_idx % BARCODE_COLS;
        let cell_px = self.cell_px;
        let stride = self.stride;
        let y_base = row * cell_px;
        let x_base = col * cell_px;

        for dy in 0..cell_px {
            let row_start = (y_base + dy) * stride + x_base;
            for px in &mut self.y_data[row_start..row_start + cell_px] {
                *px = if *px >= NV12_Y_THRESHOLD as u8 {
                    NV12_Y_BLACK
                } else {
                    NV12_Y_WHITE
                };
            }
        }
    }

    /// Simulates realistic lossy H.264/HEVC/AV1 compression artifacts on the barcode ROI:
    /// - 3x3 deblocking/ringing blur along macroblock boundaries
    /// - Additive Gaussian-like quantization noise (`approx +/- 18` luma levels)
    /// - Occasional salt-and-pepper pixel spikes
    fn apply_lossy_codec_noise(&mut self, rng: &mut XorShift64) {
        let roi_w = BARCODE_COLS * self.cell_px;
        let roi_h = BARCODE_ROWS * self.cell_px;
        let stride = self.stride;

        // 1. Copy ROI into scratch buffer and apply 3x3 weighted blur [1 2 1; 2 4 2; 1 2 1] / 16.
        for y in 0..roi_h {
            let start = y * stride;
            self.scratch_blur[start..start + roi_w]
                .copy_from_slice(&self.y_data[start..start + roi_w]);
        }

        for y in 1..roi_h - 1 {
            let prev = (y - 1) * stride;
            let curr = y * stride;
            let next = (y + 1) * stride;
            for x in 1..roi_w - 1 {
                let sum = u32::from(self.scratch_blur[prev + x - 1])
                    + 2 * u32::from(self.scratch_blur[prev + x])
                    + u32::from(self.scratch_blur[prev + x + 1])
                    + 2 * u32::from(self.scratch_blur[curr + x - 1])
                    + 4 * u32::from(self.scratch_blur[curr + x])
                    + 2 * u32::from(self.scratch_blur[curr + x + 1])
                    + u32::from(self.scratch_blur[next + x - 1])
                    + 2 * u32::from(self.scratch_blur[next + x])
                    + u32::from(self.scratch_blur[next + x + 1]);
                let blurred = (sum + 8) >> 4;

                // Additive zero-mean triangular/Gaussian-like quantization noise in [-18, +18].
                let r = rng.next_u64();
                let n1 = (r & 0x0F) as i32;
                let n2 = ((r >> 4) & 0x0F) as i32;
                let n3 = ((r >> 8) & 0x0F) as i32;
                let noise = (n1 + n2 + n3) - 22;

                // ~0.4% salt-and-pepper spike.
                let val = if (r >> 56) == 0 {
                    if (r & (1 << 20)) != 0 {
                        NV12_Y_WHITE as i32
                    } else {
                        NV12_Y_BLACK as i32
                    }
                } else {
                    (blurred as i32 + noise).clamp(0, 255)
                };

                self.y_data[curr + x] = val as u8;
            }
        }
    }

    /// Samples the center region of each 4x16 cell (ignoring outer deblocking-blurred borders),
    /// binarizes against `NV12_Y_THRESHOLD`, and returns the 8 raw codeword bytes.
    #[inline]
    fn sample_barcode(&self) -> [u8; BARCODE_CODEWORDS] {
        let cell_px = self.cell_px;
        let stride = self.stride;
        let margin = cell_px / 4; // Inner 50% core (e.g., 4x4 center of an 8x8 cell).
        let inner = cell_px - 2 * margin;
        let threshold_sum = NV12_Y_THRESHOLD * (inner * inner) as u32;

        let mut codewords = [0u8; BARCODE_CODEWORDS];

        for row in 0..BARCODE_ROWS {
            let y_start = row * cell_px + margin;
            let y_end = y_start + inner;
            for col in 0..BARCODE_COLS {
                let x_start = col * cell_px + margin;
                let x_end = x_start + inner;

                let mut sum = 0u32;
                for y in y_start..y_end {
                    let row_off = y * stride;
                    for x in x_start..x_end {
                        sum += u32::from(self.y_data[row_off + x]);
                    }
                }

                if sum >= threshold_sum {
                    let bit_idx = row * BARCODE_COLS + col;
                    codewords[bit_idx >> 3] |= 1u8 << (bit_idx & 7);
                }
            }
        }

        codewords
    }
}

/// Deterministic zero-allocation PRNG for reproducible noise injection.
struct XorShift64(u64);

impl XorShift64 {
    #[inline]
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

// ============================================================================
// 4. Zero-Allocation 10,000-Frame Latency Histogram & AGENTS.md §2.1 Gates
// ============================================================================

/// Fixed-bucket microsecond histogram: `10 µs` resolution up to `100.00 ms` (`10,000` buckets).
const HIST_BUCKET_WIDTH_US: u32 = 10;
const HIST_BUCKET_COUNT: usize = 10_000;

struct LatencyHistogram {
    buckets: Box<[u32; HIST_BUCKET_COUNT]>,
    overflow: u32,
    count: u64,
    sum_us: u64,
    min_us: u32,
    max_us: u32,
}

impl LatencyHistogram {
    fn new() -> Self {
        Self {
            buckets: Box::new([0u32; HIST_BUCKET_COUNT]),
            overflow: 0,
            count: 0,
            sum_us: 0,
            min_us: u32::MAX,
            max_us: 0,
        }
    }

    /// Records a single latency sample in microseconds with O(1) time and zero heap allocation.
    #[inline]
    fn record_us(&mut self, latency_us: u32) {
        let idx = (latency_us / HIST_BUCKET_WIDTH_US) as usize;
        if idx < HIST_BUCKET_COUNT {
            self.buckets[idx] += 1;
        } else {
            self.overflow += 1;
        }
        self.count += 1;
        self.sum_us += u64::from(latency_us);
        if latency_us < self.min_us {
            self.min_us = latency_us;
        }
        if latency_us > self.max_us {
            self.max_us = latency_us;
        }
    }

    /// Computes percentile `p` in `(0.0..=100.0)` (e.g., 50.0, 90.0, 99.0, 99.9) in microseconds.
    fn percentile_us(&self, p: f64) -> u32 {
        if self.count == 0 {
            return 0;
        }
        let target = ((self.count as f64) * (p / 100.0)).ceil().max(1.0) as u64;
        let mut cumulative = 0u64;
        for (idx, &cnt) in self.buckets.iter().enumerate() {
            cumulative += u64::from(cnt);
            if cumulative >= target {
                return (idx as u32) * HIST_BUCKET_WIDTH_US + HIST_BUCKET_WIDTH_US / 2;
            }
        }
        self.max_us
    }

    fn mean_us(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum_us as f64 / self.count as f64
        }
    }
}

/// 7-stage end-to-end pipeline latency breakdown (`AGENTS.md §2.1`).
#[derive(Debug, Clone, Copy)]
struct PipelineFrameSampleUs {
    t_cap_us: u32,
    t_enc_us: u32,
    t_pkt_us: u32,
    t_net_us: u32,
    t_depkt_us: u32,
    t_dec_us: u32,
    t_ren_us: u32,
}

impl PipelineFrameSampleUs {
    #[inline]
    const fn total_us(self) -> u32 {
        self.t_cap_us
            + self.t_enc_us
            + self.t_pkt_us
            + self.t_net_us
            + self.t_depkt_us
            + self.t_dec_us
            + self.t_ren_us
    }
}

#[derive(Debug, Clone, Copy)]
struct PipelineBudgetProfile {
    name: &'static str,
    p50_budget_us: u32,
    p99_budget_us: u32,
    cap_p99_us: u32,
    enc_p99_us: u32,
    pkt_p99_us: u32,
    net_p99_us: u32,
    depkt_p99_us: u32,
    dec_p99_us: u32,
    ren_p99_us: u32,
}

/// Exact `AGENTS.md §2.1` SLA budgets (converted from ms to µs).
const BUDGET_1080P_60_WIRED: PipelineBudgetProfile = PipelineBudgetProfile {
    name: "1080p@60Hz Wired",
    p50_budget_us: 5_400,
    p99_budget_us: 7_800,
    cap_p99_us: 1_100,
    enc_p99_us: 2_600,
    pkt_p99_us: 400,
    net_p99_us: 1_000,
    depkt_p99_us: 500,
    dec_p99_us: 2_500,
    ren_p99_us: 1_000,
};

const BUDGET_1080P_144_WIFI6: PipelineBudgetProfile = PipelineBudgetProfile {
    name: "1080p@144Hz Wi-Fi 6",
    p50_budget_us: 6_000,
    p99_budget_us: 8_000,
    cap_p99_us: 900,
    enc_p99_us: 2_300,
    pkt_p99_us: 400,
    net_p99_us: 3_200,
    depkt_p99_us: 700,
    dec_p99_us: 2_200,
    ren_p99_us: 900,
};

const BUDGET_4K_144_WIRED: PipelineBudgetProfile = PipelineBudgetProfile {
    name: "4K@144Hz Wired",
    p50_budget_us: 8_800,
    p99_budget_us: 12_200,
    cap_p99_us: 1_600,
    enc_p99_us: 4_500,
    pkt_p99_us: 800,
    net_p99_us: 1_500,
    depkt_p99_us: 1_100,
    dec_p99_us: 3_800,
    ren_p99_us: 1_500,
};

struct PipelineHistogramSuite {
    t_cap: LatencyHistogram,
    t_enc: LatencyHistogram,
    t_pkt: LatencyHistogram,
    t_net: LatencyHistogram,
    t_depkt: LatencyHistogram,
    t_dec: LatencyHistogram,
    t_ren: LatencyHistogram,
    t_total: LatencyHistogram,
}

impl PipelineHistogramSuite {
    fn new() -> Self {
        Self {
            t_cap: LatencyHistogram::new(),
            t_enc: LatencyHistogram::new(),
            t_pkt: LatencyHistogram::new(),
            t_net: LatencyHistogram::new(),
            t_depkt: LatencyHistogram::new(),
            t_dec: LatencyHistogram::new(),
            t_ren: LatencyHistogram::new(),
            t_total: LatencyHistogram::new(),
        }
    }

    #[inline]
    fn record(&mut self, s: PipelineFrameSampleUs) {
        self.t_cap.record_us(s.t_cap_us);
        self.t_enc.record_us(s.t_enc_us);
        self.t_pkt.record_us(s.t_pkt_us);
        self.t_net.record_us(s.t_net_us);
        self.t_depkt.record_us(s.t_depkt_us);
        self.t_dec.record_us(s.t_dec_us);
        self.t_ren.record_us(s.t_ren_us);
        self.t_total.record_us(s.total_us());
    }

    fn validate_budget(&self, budget: &PipelineBudgetProfile) -> Result<(), String> {
        let p50 = self.t_total.percentile_us(50.0);
        let p99 = self.t_total.percentile_us(99.0);
        if p50 > budget.p50_budget_us {
            return Err(format!(
                "{}: total P50 {} us exceeds budget {} us",
                budget.name, p50, budget.p50_budget_us
            ));
        }
        if p99 > budget.p99_budget_us {
            return Err(format!(
                "{}: total P99 {} us exceeds budget {} us",
                budget.name, p99, budget.p99_budget_us
            ));
        }

        let stages = [
            ("T_cap", self.t_cap.percentile_us(99.0), budget.cap_p99_us),
            ("T_enc", self.t_enc.percentile_us(99.0), budget.enc_p99_us),
            ("T_pkt", self.t_pkt.percentile_us(99.0), budget.pkt_p99_us),
            ("T_net", self.t_net.percentile_us(99.0), budget.net_p99_us),
            (
                "T_depkt",
                self.t_depkt.percentile_us(99.0),
                budget.depkt_p99_us,
            ),
            ("T_dec", self.t_dec.percentile_us(99.0), budget.dec_p99_us),
            ("T_ren", self.t_ren.percentile_us(99.0), budget.ren_p99_us),
        ];

        for (stage, actual, limit) in stages {
            if actual > limit {
                return Err(format!(
                    "{}: stage {} P99 {} us exceeds budget {} us",
                    budget.name, stage, actual, limit
                ));
            }
        }
        Ok(())
    }
}

/// Generates a realistic synthetic stage sample around target latencies with occasional tail jitter.
fn synth_pipeline_sample(
    rng: &mut XorShift64,
    base: [u32; 7],
    tail_jitter: [u32; 7],
) -> PipelineFrameSampleUs {
    let r = rng.next_u64();
    let is_tail = (r % 100) >= 98; // ~2% tail events
    let mut stages = [0u32; 7];
    for i in 0..7 {
        let jitter_span = if is_tail {
            tail_jitter[i]
        } else {
            tail_jitter[i] / 4
        };
        let delta = if jitter_span == 0 {
            0
        } else {
            (rng.next_u64() as u32) % (jitter_span + 1)
        };
        stages[i] = base[i] + delta;
    }
    PipelineFrameSampleUs {
        t_cap_us: stages[0],
        t_enc_us: stages[1],
        t_pkt_us: stages[2],
        t_net_us: stages[3],
        t_depkt_us: stages[4],
        t_dec_us: stages[5],
        t_ren_us: stages[6],
    }
}

// ============================================================================
// 5. Benchmarks & Verification Gates
// ============================================================================

#[test]
fn verify_hamming84_secded_exhaustive() {
    let _guard = BENCH_SERIAL_LOCK.lock().expect("lock poisoned");

    for nibble in 0u8..16 {
        let cw = hamming84_encode(nibble);
        // Even overall parity invariant.
        assert_eq!(cw.count_ones() % 2, 0);
        // Clean decode.
        assert_eq!(hamming84_decode(cw), HammingDecodeResult::Clean(nibble));

        // Exhaustive 1-bit flips: 100% corrected to original nibble.
        for bit in 0u8..8 {
            let flipped = cw ^ (1u8 << bit);
            assert_eq!(
                hamming84_decode(flipped),
                HammingDecodeResult::Corrected {
                    nibble,
                    flipped_bit: bit
                },
                "failed to correct 1-bit flip at bit {bit} for nibble {nibble:#x}"
            );
        }

        // Exhaustive 2-bit flips (C(8,2) = 28): 100% detected as DoubleBitError (0 false decodes).
        for b1 in 0u8..8 {
            for b2 in (b1 + 1)..8 {
                let flipped2 = cw ^ (1u8 << b1) ^ (1u8 << b2);
                assert_eq!(
                    hamming84_decode(flipped2),
                    HammingDecodeResult::DoubleBitError,
                    "failed to detect 2-bit flip ({b1}, {b2}) for nibble {nibble:#x}"
                );
            }
        }
    }
}

#[test]
fn bench_hamming_4x16_barcode_10000_frames_and_noise_recovery() {
    let _guard = BENCH_SERIAL_LOCK.lock().expect("lock poisoned");

    const TOTAL_FRAMES: usize = 10_000;
    const CELL_PX: usize = 8; // 16*8 = 128px wide, 4*8 = 32px tall top-left ROI
    let mut frame_plane = Nv12LumaPlane::new(256, 64, CELL_PX);
    let mut codec_hist = LatencyHistogram::new();
    let mut rng = XorShift64::new(0x5A42_4D34_5432_0001);

    let mut total_corrected_bits = 0u64;
    let mut crc_checked_ok = 0u64;

    // Warm up timer and caches before measuring zero-alloc hot loop.
    let warm_cw = encode_barcode_u32(0x1234_5678);
    frame_plane.draw_barcode(&warm_cw);
    let _ = black_box(decode_barcode_u32(&frame_plane.sample_barcode()));

    let (total_elapsed, hot_allocs) = measure_thread_allocs(|| {
        let bench_start = Instant::now();

        for frame_idx in 0..TOTAL_FRAMES {
            let t0 = Instant::now();
            // Pack 24-bit microsecond timestamp (e.g. 144Hz cadence = 6944 us/frame) + 8-bit CRC.
            let ts_us_24 = ((frame_idx as u32).wrapping_mul(6_944)) & 0x00FF_FFFF;
            let payload = pack_checked_ts24(ts_us_24);

            let codewords = encode_barcode_u32(payload);
            frame_plane.draw_barcode(&codewords);

            // Apply realistic lossy compression blur + Gaussian quantization noise + impulse spikes.
            frame_plane.apply_lossy_codec_noise(&mut rng);

            // Inject 1 single-bit cell flip into a rotating codeword on every single frame
            // (guarantees 10,000 injected 1-bit errors across all 64 cell positions).
            let corrupt_cell_idx = frame_idx % BARCODE_CELLS;
            frame_plane.corrupt_cell(corrupt_cell_idx);

            // Center-region mean binarization + Hamming(8,4) SECDED decode.
            let sampled = frame_plane.sample_barcode();
            let (decoded_word, corrected) = decode_barcode_u32(&sampled)
                .expect("single-bit cell corruption must be 100% recovered by Hamming(8,4)");
            let decoded_ts24 =
                unpack_checked_ts24(decoded_word).expect("CRC-8 must match after Hamming recovery");

            assert_eq!(decoded_ts24, ts_us_24);
            assert!(corrected >= 1);
            total_corrected_bits += u64::from(corrected);
            crc_checked_ok += 1;

            let elapsed_us = t0.elapsed().as_micros() as u32;
            codec_hist.record_us(elapsed_us);
        }

        bench_start.elapsed()
    });

    assert_eq!(
        hot_allocs, 0,
        "10,000-frame Hamming 4x16 barcode encode/render/noise/sample/decode hot path must have 0 heap allocations"
    );
    assert_eq!(crc_checked_ok, TOTAL_FRAMES as u64);
    assert_eq!(total_corrected_bits, TOTAL_FRAMES as u64);

    // Verify 1,000 double-bit corrupted frames are 100% rejected (0 false decodes!).
    const DOUBLE_BIT_TRIALS: usize = 1_000;
    let mut rejected = 0usize;
    for trial in 0..DOUBLE_BIT_TRIALS {
        let payload = pack_checked_ts24((trial as u32) * 16_667);
        let codewords = encode_barcode_u32(payload);
        frame_plane.draw_barcode(&codewords);
        frame_plane.apply_lossy_codec_noise(&mut rng);

        // Flip 2 distinct bits within the SAME codeword (`cw_idx`).
        let cw_idx = trial % BARCODE_CODEWORDS;
        let b1 = trial % 8;
        let b2 = (b1 + 1 + (trial % 7)) % 8;
        frame_plane.corrupt_cell(cw_idx * 8 + b1);
        frame_plane.corrupt_cell(cw_idx * 8 + b2);

        let sampled = frame_plane.sample_barcode();
        if decode_barcode_u32(&sampled).is_none() {
            rejected += 1;
        }
    }
    assert_eq!(
        rejected, DOUBLE_BIT_TRIALS,
        "double-bit errors within a codeword must be 100% detected and rejected (0 false decodes)"
    );

    let frames_per_sec = (TOTAL_FRAMES as f64) / total_elapsed.as_secs_f64();
    let ns_per_frame = (total_elapsed.as_nanos() as f64) / (TOTAL_FRAMES as f64);
    eprintln!(
        "[M4-T2 Hamming 4x16 Barcode] frames={} elapsed={:.2}ms throughput={:.0} frames/s ({:.1} ns/frame) \
         1-bit_corrected={}/{} 2-bit_rejected={}/{} codec_p50={}us p90={}us p99={}us p99.9={}us allocs=0",
        TOTAL_FRAMES,
        total_elapsed.as_secs_f64() * 1000.0,
        frames_per_sec,
        ns_per_frame,
        total_corrected_bits,
        TOTAL_FRAMES,
        rejected,
        DOUBLE_BIT_TRIALS,
        codec_hist.percentile_us(50.0),
        codec_hist.percentile_us(90.0),
        codec_hist.percentile_us(99.0),
        codec_hist.percentile_us(99.9),
    );
}

#[test]
fn bench_pipeline_10000_frame_histogram_and_sla_gates() {
    let _guard = BENCH_SERIAL_LOCK.lock().expect("lock poisoned");

    const FRAMES: usize = 10_000;
    let mut rng = XorShift64::new(0x5A42_534C_415F_2026);

    let scenarios: [(&PipelineBudgetProfile, [u32; 7], [u32; 7]); 3] = [
        (
            &BUDGET_1080P_60_WIRED,
            [500, 1_500, 150, 400, 200, 1_400, 500],
            [450, 800, 180, 450, 220, 800, 380],
        ),
        (
            &BUDGET_1080P_144_WIFI6,
            [400, 1_300, 150, 1_200, 200, 1_200, 400],
            [380, 750, 180, 1_300, 350, 750, 360],
        ),
        (
            &BUDGET_4K_144_WIRED,
            [700, 2_600, 300, 600, 400, 2_200, 700],
            [650, 1_400, 380, 700, 500, 1_200, 600],
        ),
    ];

    for (budget, base, tail) in scenarios {
        let mut suite = PipelineHistogramSuite::new();

        let ((), hist_allocs) = measure_thread_allocs(|| {
            for _ in 0..FRAMES {
                let sample = synth_pipeline_sample(&mut rng, base, tail);
                suite.record(sample);
            }
        });
        assert_eq!(
            hist_allocs, 0,
            "10,000-frame histogram recording must perform 0 heap allocations"
        );

        suite
            .validate_budget(budget)
            .expect("pipeline latency histogram must satisfy AGENTS.md §2.1 budget");

        eprintln!(
            "[M4-T2 SLA Gate {}] n={} mean={:.2}ms P50={:.2}ms(<= {:.2}) P90={:.2}ms P99={:.2}ms(<= {:.2}) P99.9={:.2}ms",
            budget.name,
            suite.t_total.count,
            suite.t_total.mean_us() / 1000.0,
            suite.t_total.percentile_us(50.0) as f64 / 1000.0,
            budget.p50_budget_us as f64 / 1000.0,
            suite.t_total.percentile_us(90.0) as f64 / 1000.0,
            suite.t_total.percentile_us(99.0) as f64 / 1000.0,
            budget.p99_budget_us as f64 / 1000.0,
            suite.t_total.percentile_us(99.9) as f64 / 1000.0,
        );
    }

    // Negative gate test: verify budget violations are reliably caught.
    let mut bad_suite = PipelineHistogramSuite::new();
    for _ in 0..100 {
        bad_suite.record(PipelineFrameSampleUs {
            t_cap_us: 1_500,
            t_enc_us: 3_000,
            t_pkt_us: 500,
            t_net_us: 2_000,
            t_depkt_us: 600,
            t_dec_us: 3_000,
            t_ren_us: 1_200,
        });
    }
    assert!(
        bad_suite.validate_budget(&BUDGET_1080P_60_WIRED).is_err(),
        "over-budget pipeline must fail AGENTS.md §2.1 gate"
    );
}
