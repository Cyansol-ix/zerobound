use zb_proto::{PACKET_MAX_PAYLOAD_BYTES, ProtoError};

use crate::contract::{AdaptiveFecCodec, NetError};

/// Maximum supported systematic data shards (`K <= 64`).
pub const MAX_FEC_DATA_SHARDS: usize = 64;
/// Maximum supported parity shards (`M <= 32`).
pub const MAX_FEC_PARITY_SHARDS: usize = 32;
/// Maximum total shards (`K + M <= 96`).
pub const MAX_FEC_TOTAL_SHARDS: usize = MAX_FEC_DATA_SHARDS + MAX_FEC_PARITY_SHARDS;

/// GF(2^8) irreducible primitive polynomial: `x^8 + x^4 + x^3 + x^2 + 1` (`0x11D`).
const GF256_PRIMITIVE_POLY: u16 = 0x011D;

// ============================================================================
// Compile-Time GF(2^8) Tables (Primitive Polynomial 0x11D)
// ============================================================================

struct GfTables {
    exp: [u8; 512],
    log: [u8; 256],
    inv: [u8; 256],
    mul_low: [[u8; 16]; 256],
    mul_high: [[u8; 16]; 256],
}

const fn gf_mul_slow(mut a: u8, mut b: u8) -> u8 {
    let mut acc = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            acc ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= (GF256_PRIMITIVE_POLY & 0xFF) as u8;
        }
        b >>= 1;
        i += 1;
    }
    acc
}

const fn build_gf_tables() -> GfTables {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut inv = [0u8; 256];

    let mut x = 1u16;
    let mut i = 0usize;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= GF256_PRIMITIVE_POLY;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];

    let mut a = 1usize;
    while a < 256 {
        let log_a = log[a] as usize;
        inv[a] = exp[255 - log_a];
        a += 1;
    }

    let mut mul_low = [[0u8; 16]; 256];
    let mut mul_high = [[0u8; 16]; 256];
    let mut c = 0usize;
    while c < 256 {
        let mut n = 0usize;
        while n < 16 {
            mul_low[c][n] = gf_mul_slow(c as u8, n as u8);
            mul_high[c][n] = gf_mul_slow(c as u8, (n as u8) << 4);
            n += 1;
        }
        c += 1;
    }

    GfTables {
        exp,
        log,
        inv,
        mul_low,
        mul_high,
    }
}

static GF: GfTables = build_gf_tables();

#[inline]
pub(crate) fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    GF.exp[(GF.log[a as usize] as usize) + (GF.log[b as usize] as usize)]
}

#[inline]
pub(crate) fn gf_inv(a: u8) -> u8 {
    GF.inv[a as usize]
}

/// Column-normalized Cauchy matrix entry `A[row][col]` for `row in 0..M`, `col in 0..K`:
/// - `x_row = row`, `y_col = parity_count + col` (all pairwise distinct since `M + K <= 96 < 256`).
/// - `A[row][col] = (x_0 ^ y_col) / (x_row ^ y_col)`.
///
/// Key properties:
/// 1. Every square submatrix of `[I_K; A]` is guaranteed invertible over GF(2^8).
/// 2. Row `0` is identically `1`, so parity shard `0` is ALWAYS a pure XOR of all `K` data shards.
#[inline]
fn cauchy_parity_coeff(parity_row: usize, data_col: usize, parity_count: usize) -> u8 {
    if parity_row == 0 {
        return 1;
    }
    let y_col = (parity_count + data_col) as u8;
    let den = (parity_row as u8) ^ y_col;
    gf_mul(y_col, gf_inv(den))
}

/// Computes `dst[i] ^= src[i]` using wide chunked operations.
#[inline]
fn xor_slice_in_place(dst: &mut [u8], src: &[u8]) {
    let len = dst.len().min(src.len());
    let (dst_chunks, dst_rem) = dst[..len].as_chunks_mut::<16>();
    let (src_chunks, src_rem) = src[..len].as_chunks::<16>();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
        let a = u128::from_ne_bytes(*d);
        let b = u128::from_ne_bytes(*s);
        *d = (a ^ b).to_ne_bytes();
    }
    for (d, &s) in dst_rem.iter_mut().zip(src_rem.iter()) {
        *d ^= s;
    }
}

/// Computes `dst[i] ^= gf_mul(src[i], coeff)` across slices.
///
/// Uses NEON `vqtbl1q_u8` 16-byte parallel nibble lookup when `fec-simd` is enabled on `aarch64`,
/// and a tight 16-byte chunked auto-vectorizable nibble-lookup loop on all other targets.
#[inline]
fn gf_mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        xor_slice_in_place(dst, src);
        return;
    }

    #[cfg(all(feature = "fec-simd", target_arch = "aarch64"))]
    {
        gf_mul_add_neon(dst, src, coeff);
    }

    #[cfg(not(all(feature = "fec-simd", target_arch = "aarch64")))]
    {
        gf_mul_add_scalar(dst, src, coeff);
    }
}

#[cfg(any(not(all(feature = "fec-simd", target_arch = "aarch64")), test))]
#[inline]
fn gf_mul_add_scalar(dst: &mut [u8], src: &[u8], coeff: u8) {
    let low = &GF.mul_low[coeff as usize];
    let high = &GF.mul_high[coeff as usize];
    let len = dst.len().min(src.len());

    let (dst_chunks, dst_rem) = dst[..len].as_chunks_mut::<16>();
    let (src_chunks, src_rem) = src[..len].as_chunks::<16>();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
        for i in 0..16 {
            let v = s[i];
            d[i] ^= low[(v & 0x0F) as usize] ^ high[(v >> 4) as usize];
        }
    }
    for (d, &v) in dst_rem.iter_mut().zip(src_rem.iter()) {
        *d ^= low[(v & 0x0F) as usize] ^ high[(v >> 4) as usize];
    }
}

#[cfg(all(feature = "fec-simd", target_arch = "aarch64"))]
#[inline]
fn gf_mul_add_neon(dst: &mut [u8], src: &[u8], coeff: u8) {
    use core::arch::aarch64::{
        vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst1q_u8,
    };

    let low = &GF.mul_low[coeff as usize];
    let high = &GF.mul_high[coeff as usize];
    let len = dst.len().min(src.len());
    let chunks = len / 16;

    // SAFETY:
    // - NEON is a mandatory baseline instruction set on every `aarch64` target.
    // - `low` and `high` are fixed `[u8; 16]` static arrays, so `vld1q_u8` reads exactly 16 valid bytes.
    // - For each `i in 0..chunks`, `offset = i * 16` satisfies `offset + 16 <= len <= dst.len()`
    //   and `offset + 16 <= len <= src.len()`, so every 16-byte load/store is strictly in-bounds.
    unsafe {
        let low_tbl = vld1q_u8(low.as_ptr());
        let high_tbl = vld1q_u8(high.as_ptr());
        let mask_0f = vdupq_n_u8(0x0F);

        let src_ptr = src.as_ptr();
        let dst_ptr = dst.as_mut_ptr();

        for i in 0..chunks {
            let off = i * 16;
            let v = vld1q_u8(src_ptr.add(off));
            let lo = vandq_u8(v, mask_0f);
            let hi = vshrq_n_u8::<4>(v);
            let prod = veorq_u8(vqtbl1q_u8(low_tbl, lo), vqtbl1q_u8(high_tbl, hi));
            let cur = vld1q_u8(dst_ptr.add(off));
            vst1q_u8(dst_ptr.add(off), veorq_u8(cur, prod));
        }
    }

    let rem_start = chunks * 16;
    for i in rem_start..len {
        let v = src[i];
        dst[i] ^= low[(v & 0x0F) as usize] ^ high[(v >> 4) as usize];
    }
}

/// Inverts a `k x k` matrix over GF(2^8) in-place using stack-allocated Gauss-Jordan elimination
/// (`k <= MAX_FEC_DATA_SHARDS = 64`), returning `inv` in `inv_out[0..k*k]`.
fn invert_gf_matrix(mat: &mut [u8], inv_out: &mut [u8], k: usize) -> Result<(), NetError> {
    // Initialize inv_out to the k x k identity matrix.
    for row in 0..k {
        let base = row * k;
        inv_out[base..base + k].fill(0);
        inv_out[base + row] = 1;
    }

    for col in 0..k {
        // Find non-zero pivot at or below row `col`.
        let mut pivot_row = None;
        for r in col..k {
            if mat[r * k + col] != 0 {
                pivot_row = Some(r);
                break;
            }
        }
        let Some(p_row) = pivot_row else {
            return Err(NetError::Signaling(
                "singular GF(2^8) decoding matrix".to_string(),
            ));
        };

        if p_row != col {
            for c in 0..k {
                mat.swap(col * k + c, p_row * k + c);
                inv_out.swap(col * k + c, p_row * k + c);
            }
        }

        let pivot = mat[col * k + col];
        if pivot != 1 {
            let inv_pivot = gf_inv(pivot);
            for c in 0..k {
                mat[col * k + c] = gf_mul(mat[col * k + c], inv_pivot);
                inv_out[col * k + c] = gf_mul(inv_out[col * k + c], inv_pivot);
            }
        }

        for r in 0..k {
            if r == col {
                continue;
            }
            let factor = mat[r * k + col];
            if factor == 0 {
                continue;
            }
            for c in 0..k {
                let p_m = mat[col * k + c];
                let p_i = inv_out[col * k + c];
                mat[r * k + c] ^= gf_mul(factor, p_m);
                inv_out[r * k + c] ^= gf_mul(factor, p_i);
            }
        }
    }

    Ok(())
}

// ============================================================================
// Adaptive FEC Policy & Mode Selection
// ============================================================================

/// Selected hybrid FEC operating mode per §5.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FecMode {
    /// No parity needed (`M = 0`, e.g. wired LAN zero-loss single-shard P-frame).
    Disabled,
    /// Single-shard repetition (`K = 1, M >= 1`).
    Repetition,
    /// Fast single-parity XOR path (`M = 1`).
    XorParity,
    /// Full GF(2^8) Cauchy systematic Reed-Solomon (`K <= 64, M <= 32`).
    ReedSolomon,
}

/// Dynamic FEC parity selection telemetry inputs (matching `TelemetrySyncPacket` fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecPolicyInput {
    pub data_shards: usize,
    pub loss_rate_permille: u16,
    pub burst_loss_x100: u16,
    pub is_wan: bool,
    pub is_wired_lan: bool,
    pub is_key_or_ltr_frame: bool,
}

/// Output of dynamic FEC parity calculation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FecDecision {
    pub mode: FecMode,
    pub parity_shards: usize,
    pub ratio: f64,
}

/// Dynamically computes the FEC parity ratio (5% LAN baseline up to 25% LAN / 35% WAN+burst)
/// and parity shard count `M` from real-time `loss_rate_permille` and `burst_loss_x100`.
pub fn select_adaptive_fec(input: FecPolicyInput) -> FecDecision {
    let k = input.data_shards.min(MAX_FEC_DATA_SHARDS);
    if k == 0 {
        return FecDecision {
            mode: FecMode::Disabled,
            parity_shards: 0,
            ratio: 0.0,
        };
    }

    let p = (input.loss_rate_permille.min(1000) as f64) / 1000.0;
    let l_burst = (input.burst_loss_x100.max(100) as f64) / 100.0;
    let w = if input.is_key_or_ltr_frame { 1.5 } else { 1.0 };
    let alpha_floor = if input.is_wan {
        0.10
    } else if input.is_wired_lan {
        0.03
    } else {
        0.06
    };
    let alpha_max = if input.is_wan { 0.35 } else { 0.25 };

    let alpha_raw = w * (1.6 * p + 0.035 * (l_burst - 1.0).max(0.0)) + alpha_floor;
    let alpha = alpha_raw.clamp(0.05, alpha_max);

    if k == 1 && input.is_wired_lan && !input.is_wan && input.loss_rate_permille == 0 && !input.is_key_or_ltr_frame {
        return FecDecision {
            mode: FecMode::Disabled,
            parity_shards: 0,
            ratio: 0.0,
        };
    }

    let parity = ((k as f64) * alpha)
        .ceil()
        .clamp(1.0, MAX_FEC_PARITY_SHARDS as f64) as usize;

    let mode = if k == 1 {
        FecMode::Repetition
    } else if parity == 1 {
        FecMode::XorParity
    } else {
        FecMode::ReedSolomon
    };

    FecDecision {
        mode,
        parity_shards: parity,
        ratio: alpha,
    }
}

// ============================================================================
// Hybrid Adaptive Reed-Solomon / XOR Codec
// ============================================================================

/// Hybrid systematic GF(2^8) Cauchy Reed-Solomon + fast XOR FEC codec implementing [`AdaptiveFecCodec`].
///
/// Supports arbitrary `(K, M)` with `1 <= K <= 64` and `1 <= M <= 32`, recovering up to `M`
/// simultaneous arbitrary shard erasures with zero panics on invalid or truncated inputs and
/// zero steady-state heap allocations on the hot path via a pre-allocated reusable buffer pool.
#[derive(Debug, Clone)]
pub struct HybridFecCodec {
    /// Pre-allocated reusable shard recovery buffers (`MAX_FEC_DATA_SHARDS` slots) populated by
    /// [`AdaptiveFecCodec::recover_missing`] without per-frame heap allocation or deallocation.
    recovered_bufs: Vec<Vec<u8>>,
    recovered_present: [bool; MAX_FEC_DATA_SHARDS],
    recovered_lens: [usize; MAX_FEC_DATA_SHARDS],
}

impl HybridFecCodec {
    /// Creates a codec with `MAX_FEC_DATA_SHARDS` pre-allocated recovery buffers sized to
    /// `PACKET_MAX_PAYLOAD_BYTES` (`1408 B`) so steady-state recovery performs zero heap allocations.
    pub fn new() -> Self {
        Self::with_shard_capacity(PACKET_MAX_PAYLOAD_BYTES)
    }

    /// Creates a codec with custom per-shard pre-allocated buffer capacity (in bytes).
    pub fn with_shard_capacity(shard_capacity: usize) -> Self {
        let mut recovered_bufs = Vec::with_capacity(MAX_FEC_DATA_SHARDS);
        for _ in 0..MAX_FEC_DATA_SHARDS {
            recovered_bufs.push(vec![0u8; shard_capacity]);
        }
        Self {
            recovered_bufs,
            recovered_present: [false; MAX_FEC_DATA_SHARDS],
            recovered_lens: [0usize; MAX_FEC_DATA_SHARDS],
        }
    }

    /// Returns the recovered bytes for missing data shard `idx` after a successful
    /// [`AdaptiveFecCodec::recover_missing`] call.
    #[inline]
    pub fn recovered_shard(&self, idx: usize) -> Option<&[u8]> {
        if idx < MAX_FEC_DATA_SHARDS && self.recovered_present[idx] {
            Some(&self.recovered_bufs[idx][..self.recovered_lens[idx]])
        } else {
            None
        }
    }

    /// Prepares reusable recovery buffer `idx` for `len` zeroed bytes without shrinking or freeing.
    #[inline]
    fn prepare_recovery_buf(&mut self, idx: usize, len: usize) -> &mut [u8] {
        let buf = &mut self.recovered_bufs[idx];
        if buf.len() < len {
            buf.resize(len, 0);
        }
        let slice = &mut buf[..len];
        slice.fill(0);
        slice
    }

    /// Direct zero-allocation in-place recovery when the caller provides backing storage for
    /// every shard slot along with a `present[i]` boolean mask.
    ///
    /// After returning `Ok(recovered_count)`, every previously missing data shard
    /// `i < data_count` (`!present[i]`) has been reconstructed directly in `shards[i]`.
    pub fn recover_with_present(
        &mut self,
        shards: &mut [&mut [u8]],
        present: &[bool],
        data_count: usize,
    ) -> Result<usize, NetError> {
        let total = shards.len();
        if data_count == 0 || data_count > MAX_FEC_DATA_SHARDS {
            return Err(NetError::Proto(ProtoError::PayloadTooLarge {
                len: data_count,
                max: MAX_FEC_DATA_SHARDS,
            }));
        }
        if total < data_count || present.len() != total {
            return Err(NetError::Proto(ProtoError::BufferTooSmall {
                expected: data_count,
                actual: total.min(present.len()),
            }));
        }
        let parity_count = total - data_count;
        if parity_count > MAX_FEC_PARITY_SHARDS {
            return Err(NetError::Proto(ProtoError::PayloadTooLarge {
                len: parity_count,
                max: MAX_FEC_PARITY_SHARDS,
            }));
        }

        let shard_len = shards[0].len();
        for s in shards.iter() {
            if s.len() != shard_len {
                return Err(NetError::Proto(ProtoError::BufferTooSmall {
                    expected: shard_len,
                    actual: s.len(),
                }));
            }
        }

        let mut missing_data = [0usize; MAX_FEC_DATA_SHARDS];
        let mut missing_count = 0usize;
        let mut present_indices = [0usize; MAX_FEC_DATA_SHARDS];
        let mut present_count = 0usize;

        for (idx, &is_present) in present.iter().enumerate() {
            if is_present {
                if present_count < data_count {
                    present_indices[present_count] = idx;
                    present_count += 1;
                }
            } else if idx < data_count {
                missing_data[missing_count] = idx;
                missing_count += 1;
            }
        }

        if missing_count == 0 {
            return Ok(0);
        }
        if present_count < data_count {
            return Err(NetError::Proto(ProtoError::BufferTooSmall {
                expected: data_count,
                actual: present_count,
            }));
        }
        if shard_len == 0 {
            return Ok(missing_count);
        }

        // Fast XOR path: exactly 1 missing data shard and parity shard 0 (pure XOR) is present.
        if missing_count == 1 && parity_count >= 1 && present[data_count] {
            let m = missing_data[0];
            let (left, rest) = shards.split_at_mut(m);
            let (target, right) = rest.split_first_mut().ok_or(NetError::Proto(
                ProtoError::InvalidSlot(m as u32),
            ))?;
            target.fill(0);
            for s in left.iter() {
                xor_slice_in_place(target, s);
            }
            for (offset, s) in right.iter().enumerate() {
                let abs_idx = m + 1 + offset;
                if abs_idx <= data_count {
                    xor_slice_in_place(target, s);
                }
            }
            return Ok(1);
        }

        // General GF(2^8) Cauchy matrix inversion on fixed stack storage (zero heap allocation).
        let k = data_count;
        let mut mat = [0u8; MAX_FEC_DATA_SHARDS * MAX_FEC_DATA_SHARDS];
        let mut inv = [0u8; MAX_FEC_DATA_SHARDS * MAX_FEC_DATA_SHARDS];

        for (row, &shard_idx) in present_indices.iter().enumerate().take(k) {
            let row_base = row * k;
            if shard_idx < k {
                mat[row_base + shard_idx] = 1;
            } else {
                let p_row = shard_idx - k;
                for col in 0..k {
                    mat[row_base + col] = cauchy_parity_coeff(p_row, col, parity_count);
                }
            }
        }

        invert_gf_matrix(&mut mat[..k * k], &mut inv[..k * k], k)?;

        for &m in &missing_data[..missing_count] {
            // Reconstruct missing data shard `m`: row `m` of `inv` times the `k` present shards.
            let (left, rest) = shards.split_at_mut(m);
            let (target, right) = rest.split_first_mut().ok_or(NetError::Proto(
                ProtoError::InvalidSlot(m as u32),
            ))?;
            target.fill(0);
            let inv_row_base = m * k;
            for (col, &src_idx) in present_indices[..k].iter().enumerate() {
                let coeff = inv[inv_row_base + col];
                if coeff == 0 {
                    continue;
                }
                let src: &[u8] = if src_idx < m {
                    left[src_idx]
                } else {
                    right[src_idx - m - 1]
                };
                gf_mul_add_slice(target, src, coeff);
            }
        }

        Ok(missing_count)
    }
}

impl Default for HybridFecCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl AdaptiveFecCodec for HybridFecCodec {
    fn encode_parity(
        &mut self,
        data_shards: &[&[u8]],
        parity_out: &mut [&mut [u8]],
    ) -> Result<(), NetError> {
        let k = data_shards.len();
        let m = parity_out.len();
        if k == 0 || k > MAX_FEC_DATA_SHARDS {
            return Err(NetError::Proto(ProtoError::PayloadTooLarge {
                len: k,
                max: MAX_FEC_DATA_SHARDS,
            }));
        }
        if m == 0 {
            return Ok(());
        }
        if m > MAX_FEC_PARITY_SHARDS {
            return Err(NetError::Proto(ProtoError::PayloadTooLarge {
                len: m,
                max: MAX_FEC_PARITY_SHARDS,
            }));
        }

        let shard_len = data_shards[0].len();
        for s in data_shards {
            if s.len() != shard_len {
                return Err(NetError::Proto(ProtoError::BufferTooSmall {
                    expected: shard_len,
                    actual: s.len(),
                }));
            }
        }
        for p in parity_out.iter() {
            if p.len() != shard_len {
                return Err(NetError::Proto(ProtoError::BufferTooSmall {
                    expected: shard_len,
                    actual: p.len(),
                }));
            }
        }

        if shard_len == 0 {
            return Ok(());
        }

        // Parity shard 0 is ALWAYS pure XOR of all K data shards (fast path when M == 1 too).
        parity_out[0].copy_from_slice(data_shards[0]);
        for src in &data_shards[1..] {
            xor_slice_in_place(parity_out[0], src);
        }

        // Remaining parity shards 1..M use GF(2^8) column-normalized Cauchy coefficients.
        for (p_row, p_buf) in parity_out.iter_mut().enumerate().skip(1) {
            p_buf.fill(0);
            for (d_col, src) in data_shards.iter().enumerate() {
                let coeff = cauchy_parity_coeff(p_row, d_col, m);
                gf_mul_add_slice(p_buf, src, coeff);
            }
        }

        Ok(())
    }

    fn recover_missing(
        &mut self,
        shards: &mut [Option<&mut [u8]>],
        data_count: usize,
    ) -> Result<usize, NetError> {
        let total = shards.len();
        if data_count == 0 || data_count > MAX_FEC_DATA_SHARDS {
            return Err(NetError::Proto(ProtoError::PayloadTooLarge {
                len: data_count,
                max: MAX_FEC_DATA_SHARDS,
            }));
        }
        if total < data_count {
            return Err(NetError::Proto(ProtoError::BufferTooSmall {
                expected: data_count,
                actual: total,
            }));
        }
        let parity_count = total - data_count;
        if parity_count > MAX_FEC_PARITY_SHARDS {
            return Err(NetError::Proto(ProtoError::PayloadTooLarge {
                len: parity_count,
                max: MAX_FEC_PARITY_SHARDS,
            }));
        }

        let mut shard_len: Option<usize> = None;
        let mut missing_data = [0usize; MAX_FEC_DATA_SHARDS];
        let mut missing_count = 0usize;
        let mut present_indices = [0usize; MAX_FEC_DATA_SHARDS];
        let mut present_count = 0usize;

        for (idx, slot) in shards.iter().enumerate() {
            match slot {
                Some(buf) => {
                    if let Some(expected) = shard_len {
                        if buf.len() != expected {
                            return Err(NetError::Proto(ProtoError::BufferTooSmall {
                                expected,
                                actual: buf.len(),
                            }));
                        }
                    } else {
                        shard_len = Some(buf.len());
                    }
                    if present_count < data_count {
                        present_indices[present_count] = idx;
                        present_count += 1;
                    }
                }
                None => {
                    if idx < data_count {
                        missing_data[missing_count] = idx;
                        missing_count += 1;
                    }
                }
            }
        }

        self.recovered_present.fill(false);

        if missing_count == 0 {
            return Ok(0);
        }
        if present_count < data_count {
            return Err(NetError::Proto(ProtoError::BufferTooSmall {
                expected: data_count,
                actual: present_count,
            }));
        }

        let len = shard_len.unwrap_or(0);
        if len == 0 {
            for &m in &missing_data[..missing_count] {
                self.recovered_lens[m] = 0;
                self.recovered_present[m] = true;
            }
            return Ok(missing_count);
        }

        // Fast XOR path: exactly 1 missing data shard and parity shard 0 is present.
        if missing_count == 1 && parity_count >= 1 && shards[data_count].is_some() {
            let m = missing_data[0];
            let out = self.prepare_recovery_buf(m, len);
            for (idx, slot) in shards.iter().enumerate().take(data_count + 1) {
                if idx == m {
                    continue;
                }
                if let Some(buf) = slot.as_deref() {
                    xor_slice_in_place(out, buf);
                }
            }
            self.recovered_lens[m] = len;
            self.recovered_present[m] = true;
            return Ok(1);
        }

        let k = data_count;
        let mut mat = [0u8; MAX_FEC_DATA_SHARDS * MAX_FEC_DATA_SHARDS];
        let mut inv = [0u8; MAX_FEC_DATA_SHARDS * MAX_FEC_DATA_SHARDS];

        for (row, &shard_idx) in present_indices.iter().enumerate().take(k) {
            let row_base = row * k;
            if shard_idx < k {
                mat[row_base + shard_idx] = 1;
            } else {
                let p_row = shard_idx - k;
                for col in 0..k {
                    mat[row_base + col] = cauchy_parity_coeff(p_row, col, parity_count);
                }
            }
        }

        invert_gf_matrix(&mut mat[..k * k], &mut inv[..k * k], k)?;

        for &m in &missing_data[..missing_count] {
            let out = self.prepare_recovery_buf(m, len);
            let inv_row_base = m * k;
            for (col, &src_idx) in present_indices[..k].iter().enumerate() {
                let coeff = inv[inv_row_base + col];
                if coeff == 0 {
                    continue;
                }
                if let Some(src) = shards[src_idx].as_deref() {
                    gf_mul_add_slice(out, src, coeff);
                }
            }
            self.recovered_lens[m] = len;
            self.recovered_present[m] = true;
        }

        Ok(missing_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neon_and_scalar_gf_mul_add_are_bit_exact() {
        let src: Vec<u8> = (0u8..=255).chain(0u8..19).collect();
        for coeff in 0u8..=255 {
            let mut dst_simd = vec![0xA5u8; src.len()];
            let mut dst_ref = vec![0xA5u8; src.len()];
            gf_mul_add_slice(&mut dst_simd, &src, coeff);
            gf_mul_add_scalar(&mut dst_ref, &src, coeff);
            assert_eq!(dst_simd, dst_ref, "mismatch at coeff={coeff}");
        }
    }

    #[test]
    fn recover_missing_reuses_preallocated_buffers_without_reallocation() {
        let mut codec = HybridFecCodec::new();
        let initial_ptrs: Vec<*const u8> = codec.recovered_bufs.iter().map(|b| b.as_ptr()).collect();
        let initial_caps: Vec<usize> = codec.recovered_bufs.iter().map(|b| b.capacity()).collect();

        let k = 8usize;
        let m = 3usize;
        let shard_len = 1148usize;
        let originals: Vec<Vec<u8>> = (0..k)
            .map(|s| (0..shard_len).map(|i| ((s * 29 + i) & 0xFF) as u8).collect())
            .collect();
        let data_refs: Vec<&[u8]> = originals.iter().map(|v| v.as_slice()).collect();
        let mut parity: Vec<Vec<u8>> = (0..m).map(|_| vec![0u8; shard_len]).collect();
        let mut parity_mut: Vec<&mut [u8]> = parity.iter_mut().map(|v| v.as_mut_slice()).collect();
        codec.encode_parity(&data_refs, &mut parity_mut).unwrap();

        // Repeated steady-state recovery rounds (both fast XOR single-loss and RS multi-loss).
        for round in 0..8usize {
            let mut backing = originals.clone();
            backing.extend(parity.clone());
            let mut opt: Vec<Option<&mut [u8]>> = backing
                .iter_mut()
                .enumerate()
                .map(|(idx, buf)| {
                    if round % 2 == 0 {
                        if idx == (round % k) { None } else { Some(buf.as_mut_slice()) }
                    } else if idx == 0 || idx == 3 || idx == 7 {
                        None
                    } else {
                        Some(buf.as_mut_slice())
                    }
                })
                .collect();

            let expected = if round % 2 == 0 { 1 } else { 3 };
            assert_eq!(codec.recover_missing(&mut opt, k).unwrap(), expected);

            // Verify every pre-allocated buffer pointer & capacity remained strictly unchanged!
            for idx in 0..MAX_FEC_DATA_SHARDS {
                assert_eq!(
                    codec.recovered_bufs[idx].as_ptr(),
                    initial_ptrs[idx],
                    "buffer pointer for slot {idx} changed on round {round} (unexpected reallocation)"
                );
                assert_eq!(
                    codec.recovered_bufs[idx].capacity(),
                    initial_caps[idx],
                    "buffer capacity for slot {idx} changed on round {round}"
                );
            }
        }
    }
}
