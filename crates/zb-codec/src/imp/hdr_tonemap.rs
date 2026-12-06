//! HDR10 (ST.2084 PQ / ITU-R BT.2020) -> SDR (ITU-R BT.709) GPU tone-mapping math,
//! gamut matrix, color-space negotiation, and uniform packing.
//!
//! Matches the exact HLSL (`native/windows/src/av/`) and Metal (`native/macos/src/av/`)
//! GPU shaders bit-for-bit in EOTF, BT.2020->BT.709 matrix, ACES Filmic / Extended Reinhard
//! tone-mapping curves, and BT.709 OETF. Zero heap allocation on hot paths.

use zb_proto::{ColorSpace, PixelFormat};

// ============================================================================
// SMPTE ST.2084 (PQ) & ITU-R BT.2020 -> BT.709 Constants
// ============================================================================

/// SMPTE ST.2084 PQ constant m1 = 2610 / 16384.
pub const PQ_M1: f32 = 2610.0 / 16384.0;
/// SMPTE ST.2084 PQ constant m2 = 2523 / 32.
pub const PQ_M2: f32 = 2523.0 / 32.0;
/// SMPTE ST.2084 PQ constant c1 = 3424 / 4096.
pub const PQ_C1: f32 = 3424.0 / 4096.0;
/// SMPTE ST.2084 PQ constant c2 = 2413 / 128.
pub const PQ_C2: f32 = 2413.0 / 128.0;
/// SMPTE ST.2084 PQ constant c3 = 2392 / 128.
pub const PQ_C3: f32 = 2392.0 / 128.0;
/// SMPTE ST.2084 absolute peak luminance in cd/m^2 (nits).
pub const PQ_PEAK_LUMINANCE_NITS: f32 = 10_000.0;

/// ITU-R BT.2408 standard SDR reference diffuse white luminance (nits).
pub const DEFAULT_SDR_TARGET_PEAK_NITS: f32 = 203.0;
/// Default HDR10 mastering peak luminance (nits) used for Reinhard white-point scaling.
pub const DEFAULT_HDR_SOURCE_PEAK_NITS: f32 = 1_000.0;

/// Minimum allowed SDR reference luminance (nits).
pub const MIN_SDR_TARGET_PEAK_NITS: f32 = 80.0;
/// Maximum allowed SDR reference luminance (nits).
pub const MAX_SDR_TARGET_PEAK_NITS: f32 = 400.0;

/// Exact ITU-R BT.2407 linear RGB BT.2020 -> BT.709 3x3 conversion matrix (D65 white point).
/// Each row sums identically to `1.0`, preserving neutral gray and D65 white.
pub const BT2020_TO_BT709_MATRIX: [[f32; 3]; 3] = [
    [1.660_491, -0.587_641_1, -0.072_849_9],
    [-0.124_550_5, 1.132_899_9, -0.008_349_4],
    [-0.018_150_8, -0.100_578_9, 1.118_729_7],
];

/// GPU tone-mapping curve selector (mirrors HLSL / Metal `tonemap_op` uniform values).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToneMapOperator {
    /// Lossless passthrough (no tone-mapping; used for SDR->SDR or HDR10->HDR10 native display).
    Bypass = 0,
    /// ACES Filmic fitted curve (Narkowicz 2015) — crisp contrast and highlight roll-off.
    AcesFilmic = 1,
    /// Extended Reinhard curve calibrated to `source_peak_nits / sdr_target_peak_nits`.
    Reinhard = 2,
}

/// Result of negotiating HDR/SDR pipeline behavior between source stream and display target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrPipelineDecision {
    /// Source is SDR BT.709: direct YUV->RGB without HDR EOTF or tone mapping.
    PassthroughSdr,
    /// Both source and target display support native HDR10 (BT.2020 PQ / P010): lossless bypass.
    PassthroughHdr10P010,
    /// Source is HDR10 PQ BT.2020, target is SDR BT.709: run GPU shader tone mapping in-place.
    GpuToneMapToSdr { operator: ToneMapOperator },
}

/// Configuration for HDR10 -> SDR negotiation and GPU shader uniform generation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrTonemapConfig {
    pub source_color_space: ColorSpace,
    pub source_pixel_format: PixelFormat,
    pub target_color_space: ColorSpace,
    pub target_supports_hdr10_p010: bool,
    pub operator: ToneMapOperator,
    pub sdr_target_peak_nits: f32,
    pub source_peak_nits: f32,
}

impl Default for HdrTonemapConfig {
    fn default() -> Self {
        Self::hdr10_to_sdr(ToneMapOperator::AcesFilmic)
    }
}

impl HdrTonemapConfig {
    /// Preset for converting an HDR10 (BT.2020 PQ, P010) source to SDR BT.709 on GPU.
    pub const fn hdr10_to_sdr(operator: ToneMapOperator) -> Self {
        Self {
            source_color_space: ColorSpace::Bt2020PqHdr,
            source_pixel_format: PixelFormat::P010,
            target_color_space: ColorSpace::Bt709Full,
            target_supports_hdr10_p010: false,
            operator,
            sdr_target_peak_nits: DEFAULT_SDR_TARGET_PEAK_NITS,
            source_peak_nits: DEFAULT_HDR_SOURCE_PEAK_NITS,
        }
    }

    /// Preset for end-to-end HDR10 P010 passthrough when both Host and Client support HDR10.
    pub const fn hdr10_passthrough() -> Self {
        Self {
            source_color_space: ColorSpace::Bt2020PqHdr,
            source_pixel_format: PixelFormat::P010,
            target_color_space: ColorSpace::Bt2020PqHdr,
            target_supports_hdr10_p010: true,
            operator: ToneMapOperator::Bypass,
            sdr_target_peak_nits: DEFAULT_SDR_TARGET_PEAK_NITS,
            source_peak_nits: DEFAULT_HDR_SOURCE_PEAK_NITS,
        }
    }

    /// Preset for standard SDR BT.709 passthrough.
    pub const fn sdr_passthrough(full_range: bool) -> Self {
        let cs = if full_range {
            ColorSpace::Bt709Full
        } else {
            ColorSpace::Bt709Limited
        };
        Self {
            source_color_space: cs,
            source_pixel_format: PixelFormat::Nv12,
            target_color_space: ColorSpace::Bt709Full,
            target_supports_hdr10_p010: false,
            operator: ToneMapOperator::Bypass,
            sdr_target_peak_nits: DEFAULT_SDR_TARGET_PEAK_NITS,
            source_peak_nits: DEFAULT_SDR_TARGET_PEAK_NITS,
        }
    }

    /// Returns clamped SDR reference diffuse white luminance in nits (`80..=400`).
    #[inline]
    pub fn clamped_sdr_nits(&self) -> f32 {
        if !self.sdr_target_peak_nits.is_finite() {
            return DEFAULT_SDR_TARGET_PEAK_NITS;
        }
        self.sdr_target_peak_nits
            .clamp(MIN_SDR_TARGET_PEAK_NITS, MAX_SDR_TARGET_PEAK_NITS)
    }

    /// Returns clamped HDR mastering peak luminance in nits (`sdr_target..=10000`).
    #[inline]
    pub fn clamped_source_peak_nits(&self) -> f32 {
        let sdr = self.clamped_sdr_nits();
        if !self.source_peak_nits.is_finite() {
            return DEFAULT_HDR_SOURCE_PEAK_NITS.max(sdr);
        }
        self.source_peak_nits.clamp(sdr, PQ_PEAK_LUMINANCE_NITS)
    }

    /// Negotiates whether HDR10 passthrough can bypass tone mapping losslessly or whether
    /// GPU ACES/Reinhard tone mapping to BT.709 SDR is required.
    pub const fn negotiate_decision(&self) -> HdrPipelineDecision {
        if !matches!(self.source_color_space, ColorSpace::Bt2020PqHdr) {
            return HdrPipelineDecision::PassthroughSdr;
        }
        if self.target_supports_hdr10_p010
            && matches!(self.target_color_space, ColorSpace::Bt2020PqHdr)
            && matches!(
                self.source_pixel_format,
                PixelFormat::P010 | PixelFormat::Rgb10A2
            )
        {
            return HdrPipelineDecision::PassthroughHdr10P010;
        }
        let op = match self.operator {
            ToneMapOperator::Bypass => ToneMapOperator::AcesFilmic,
            other => other,
        };
        HdrPipelineDecision::GpuToneMapToSdr { operator: op }
    }

    /// Packs shader uniform constants matching the HLSL / Metal constant buffers (16-byte aligned).
    pub fn to_gpu_uniforms(&self) -> GpuToneMapUniforms {
        let decision = self.negotiate_decision();
        let (is_hdr_pq, tonemap_op) = match decision {
            HdrPipelineDecision::PassthroughSdr => (0u32, ToneMapOperator::Bypass as u32),
            HdrPipelineDecision::PassthroughHdr10P010 => (1u32, ToneMapOperator::Bypass as u32),
            HdrPipelineDecision::GpuToneMapToSdr { operator } => (1u32, operator as u32),
        };
        GpuToneMapUniforms {
            is_hdr_pq,
            tonemap_op,
            sdr_target_peak_nits: self.clamped_sdr_nits(),
            source_peak_nits: self.clamped_source_peak_nits(),
        }
    }
}

/// 16-byte aligned uniform block shared conceptually with D3D11 HLSL and Metal shaders.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuToneMapUniforms {
    pub is_hdr_pq: u32,
    pub tonemap_op: u32,
    pub sdr_target_peak_nits: f32,
    pub source_peak_nits: f32,
}

// ============================================================================
// Pure Mathematical Reference Functions (ST.2084 PQ, BT.2020->BT.709, ACES, Reinhard)
// ============================================================================

/// SMPTE ST.2084 PQ EOTF: converts normalized PQ signal `[0.0, 1.0]` to linear luminance
/// in cd/m^2 (nits) `[0.0, 10000.0]`. Strictly monotonic and NaN-safe.
#[inline]
pub fn pq_eotf_nits(pq_norm: f32) -> f32 {
    if !pq_norm.is_finite() || pq_norm <= 0.0 {
        return 0.0;
    }
    let e = pq_norm.min(1.0);
    let ep = e.powf(1.0 / PQ_M2);
    let num = (ep - PQ_C1).max(0.0);
    let den = (PQ_C2 - PQ_C3 * ep).max(1e-7);
    let linear = (num / den).powf(1.0 / PQ_M1);
    (linear * PQ_PEAK_LUMINANCE_NITS).clamp(0.0, PQ_PEAK_LUMINANCE_NITS)
}

/// SMPTE ST.2084 PQ inverse EOTF (OETF): converts linear luminance in nits `[0.0, 10000.0]`
/// to normalized PQ signal `[0.0, 1.0]`.
#[inline]
pub fn pq_oetf_from_nits(nits: f32) -> f32 {
    if !nits.is_finite() || nits <= 0.0 {
        return 0.0;
    }
    let y = (nits / PQ_PEAK_LUMINANCE_NITS).clamp(0.0, 1.0);
    let ym1 = y.powf(PQ_M1);
    let pq = ((PQ_C1 + PQ_C2 * ym1) / (1.0 + PQ_C3 * ym1)).powf(PQ_M2);
    pq.clamp(0.0, 1.0)
}

/// Converts linear RGB from ITU-R BT.2020 primaries to ITU-R BT.709 primaries using
/// [`BT2020_TO_BT709_MATRIX`].
#[inline]
pub fn bt2020_to_bt709_linear(rgb2020: [f32; 3]) -> [f32; 3] {
    let r = rgb2020[0];
    let g = rgb2020[1];
    let b = rgb2020[2];
    [
        BT2020_TO_BT709_MATRIX[0][0] * r
            + BT2020_TO_BT709_MATRIX[0][1] * g
            + BT2020_TO_BT709_MATRIX[0][2] * b,
        BT2020_TO_BT709_MATRIX[1][0] * r
            + BT2020_TO_BT709_MATRIX[1][1] * g
            + BT2020_TO_BT709_MATRIX[1][2] * b,
        BT2020_TO_BT709_MATRIX[2][0] * r
            + BT2020_TO_BT709_MATRIX[2][1] * g
            + BT2020_TO_BT709_MATRIX[2][2] * b,
    ]
}

/// ACES Filmic scalar tone-mapping curve (Narkowicz 2015 fit).
/// Monotonically non-decreasing on `[0, +inf)` and strictly clamped to `[0.0, 1.0]`.
#[inline]
pub fn tonemap_aces_filmic_scalar(x: f32) -> f32 {
    if !x.is_finite() || x <= 0.0 {
        return 0.0;
    }
    const A: f32 = 2.51;
    const B: f32 = 0.03;
    const C: f32 = 2.43;
    const D: f32 = 0.59;
    const E: f32 = 0.14;
    let mapped = (x * (A * x + B)) / (x * (C * x + D) + E);
    mapped.clamp(0.0, 1.0)
}

/// Extended Reinhard scalar tone-mapping curve with configurable `white_point >= 1.0`.
/// Monotonically non-decreasing on `[0, +inf)`, maps `0.0 -> 0.0`, `white_point -> 1.0`,
/// and strictly clamps output to `[0.0, 1.0]`.
#[inline]
pub fn tonemap_reinhard_scalar(x: f32, white_point: f32) -> f32 {
    if !x.is_finite() || x <= 0.0 {
        return 0.0;
    }
    let wp = if white_point.is_finite() {
        white_point.max(1.0)
    } else {
        1.0
    };
    let inv_wp2 = 1.0 / (wp * wp);
    let mapped = (x * (1.0 + x * inv_wp2)) / (1.0 + x);
    mapped.clamp(0.0, 1.0)
}

/// ITU-R BT.709 OETF: encodes linear light `[0.0, 1.0]` to gamma-encoded BT.709 `[0.0, 1.0]`.
#[inline]
pub fn linear_to_bt709_oetf(linear: f32) -> f32 {
    if !linear.is_finite() || linear <= 0.0 {
        return 0.0;
    }
    let l = linear.min(1.0);
    if l < 0.018 {
        (4.5 * l).clamp(0.0, 1.0)
    } else {
        (1.099 * l.powf(0.45) - 0.099).clamp(0.0, 1.0)
    }
}

/// Full HDR10 (BT.2020 PQ) -> SDR (BT.709) per-pixel reference transformation matching the
/// GPU HLSL and Metal shaders.
///
/// When `config.negotiate_decision()` resolves to passthrough (SDR->SDR or HDR10->HDR10),
/// input values are returned clamped to `[0.0, 1.0]` without tone-mapping distortion.
#[inline]
pub fn tonemap_hdr10_pq_rgb_to_sdr_bt709(
    pq_rgb: [f32; 3],
    config: &HdrTonemapConfig,
) -> [f32; 3] {
    let operator = match config.negotiate_decision() {
        HdrPipelineDecision::PassthroughSdr | HdrPipelineDecision::PassthroughHdr10P010 => {
            return [
                sanitize_unit(pq_rgb[0]),
                sanitize_unit(pq_rgb[1]),
                sanitize_unit(pq_rgb[2]),
            ];
        }
        HdrPipelineDecision::GpuToneMapToSdr { operator } => operator,
    };

    let sdr_nits = config.clamped_sdr_nits();
    let peak_nits = config.clamped_source_peak_nits();
    let white_point = (peak_nits / sdr_nits).max(1.0);

    // 1. ST.2084 PQ EOTF -> linear BT.2020 luminance normalized to SDR diffuse white = 1.0.
    let lin2020 = [
        pq_eotf_nits(pq_rgb[0]) / sdr_nits,
        pq_eotf_nits(pq_rgb[1]) / sdr_nits,
        pq_eotf_nits(pq_rgb[2]) / sdr_nits,
    ];

    // 2. Linear BT.2020 -> Linear BT.709 gamut conversion (clamp out-of-gamut negatives to 0).
    let lin709 = bt2020_to_bt709_linear(lin2020);
    let r_in = lin709[0].max(0.0);
    let g_in = lin709[1].max(0.0);
    let b_in = lin709[2].max(0.0);

    // 3. Tone-mapping curve (ACES Filmic or Extended Reinhard).
    let (r_tm, g_tm, b_tm) = match operator {
        ToneMapOperator::Reinhard => (
            tonemap_reinhard_scalar(r_in, white_point),
            tonemap_reinhard_scalar(g_in, white_point),
            tonemap_reinhard_scalar(b_in, white_point),
        ),
        ToneMapOperator::AcesFilmic | ToneMapOperator::Bypass => (
            tonemap_aces_filmic_scalar(r_in),
            tonemap_aces_filmic_scalar(g_in),
            tonemap_aces_filmic_scalar(b_in),
        ),
    };

    // 4. BT.709 OETF -> display-ready SDR `[0.0, 1.0]`.
    [
        linear_to_bt709_oetf(r_tm),
        linear_to_bt709_oetf(g_tm),
        linear_to_bt709_oetf(b_tm),
    ]
}

#[inline]
fn sanitize_unit(v: f32) -> f32 {
    if !v.is_finite() {
        0.0
    } else {
        v.clamp(0.0, 1.0)
    }
}
