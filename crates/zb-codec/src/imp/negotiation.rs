//! Capability-driven codec, high-refresh preset, and `YUV444` text-sharp mode negotiation.
//!
//! Implements:
//! - Hardware codec negotiation priority matrix (`AV1 -> HEVC -> H.264`), with optional
//!   real-time AV1 encode latency gating (`<= 1.8 ms`).
//! - `EncodingProfileMode::OfficeTextSharp`: negotiates hardware `PixelFormat::Yuv444`
//!   when both Host & Client support hardware 4:4:4 (e.g. NVENC Turing+ / Apple Silicon
//!   VideoToolbox), and automatically falls back to high-bitrate `PixelFormat::Nv12` +
//!   `text_sharpen_hint = true` + tight QP (`12..=18`) when either peer lacks hardware
//!   4:4:4 decode (e.g. 4:2:0-only Android SoCs) so CPU software decode is NEVER triggered.
//! - Validated high-refresh presets (`1080p@60`, `1080p@144`, `1080p@240`, `4K@60`, `4K@144`)
//!   with exact slice counts (`4` for 1080p, `8` for 4K), VBV/bitrate budgets, and strict
//!   `zero_reorder_delay = true` (0 B-frames).

use crate::contract::EncoderConfig;
use crate::imp::config_guard::{
    DEFAULT_SLICE_COUNT_4K, DEFAULT_SLICE_COUNT_1080P, MIN_GDR_PERIOD_FRAMES, ValidatedEncoderPlan,
    recommended_slice_count, validate_low_latency_config,
};
use zb_capture::MediaError;
use zb_proto::{EncodingProfileMode, PathProfile, PixelFormat, VideoCodecType};

/// Maximum real-time host encode latency allowed to select AV1 (`1.8 ms`).
pub const AV1_REALTIME_MAX_ENCODE_US: u32 = 1_800;

/// Strict codec negotiation priority order (`AV1 -> HEVC -> H.264`).
pub const CODEC_NEGOTIATION_PRIORITY: [VideoCodecType; 3] = [
    VideoCodecType::Av1,
    VideoCodecType::Hevc,
    VideoCodecType::H264,
];

/// Office/text mode minimum QP bound (preserves crisp thin strokes and subpixel font edges).
pub const OFFICE_TEXT_MIN_QP: u8 = 12;
/// Office/text mode maximum QP bound when hardware `YUV444` is active.
pub const OFFICE_TEXT_444_MAX_QP: u8 = 24;
/// Tighter maximum QP bound when `OfficeTextSharp` falls back to high-bitrate `NV12`.
pub const OFFICE_TEXT_420_FALLBACK_MAX_QP: u8 = 18;

/// Hardware media capabilities advertised by a Host (encode) or Client (decode) peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerMediaCapabilities {
    pub hw_av1: bool,
    pub hw_hevc: bool,
    pub hw_h264: bool,
    pub hw_yuv444_av1: bool,
    pub hw_yuv444_hevc: bool,
    pub hw_yuv444_h264: bool,
    pub hw_10bit_hdr: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub supports_ltr: bool,
    /// Optional measured real-time AV1 encode latency on host (microseconds).
    /// When `Some(us)` and `us > AV1_REALTIME_MAX_ENCODE_US`, AV1 is skipped in favor of HEVC.
    pub av1_encode_us: Option<u32>,
}

impl PeerMediaCapabilities {
    /// NVIDIA Turing / Ampere (RTX 20 / 30): HEVC + H.264 + HW YUV444 + 10-bit + 2-slot LTR.
    pub const fn nvenc_turing_plus() -> Self {
        Self {
            hw_av1: false,
            hw_hevc: true,
            hw_h264: true,
            hw_yuv444_av1: false,
            hw_yuv444_hevc: true,
            hw_yuv444_h264: true,
            hw_10bit_hdr: true,
            max_width: 3840,
            max_height: 2160,
            max_fps: 240,
            supports_ltr: true,
            av1_encode_us: None,
        }
    }

    /// NVIDIA Ada Lovelace+ (RTX 40+): AV1 + HEVC + H.264 + HW YUV444 + 10-bit + LTR.
    pub const fn nvenc_ada_rtx40() -> Self {
        Self {
            hw_av1: true,
            hw_hevc: true,
            hw_h264: true,
            hw_yuv444_av1: false,
            hw_yuv444_hevc: true,
            hw_yuv444_h264: true,
            hw_10bit_hdr: true,
            max_width: 3840,
            max_height: 2160,
            max_fps: 240,
            supports_ltr: true,
            av1_encode_us: Some(1_100),
        }
    }

    /// Apple Silicon Pro / Max / Ultra VideoToolbox: HEVC Main444 + H.264 + 10-bit HDR,
    /// up to 4K@144Hz / 1080p@240Hz on external high-refresh displays.
    pub const fn apple_silicon_pro_max() -> Self {
        Self {
            hw_av1: false,
            hw_hevc: true,
            hw_h264: true,
            hw_yuv444_av1: false,
            hw_yuv444_hevc: true,
            hw_yuv444_h264: false,
            hw_10bit_hdr: true,
            max_width: 3840,
            max_height: 2160,
            max_fps: 240,
            supports_ltr: true,
            av1_encode_us: None,
        }
    }

    /// Apple Silicon M3+ client decoder: AV1 HW decode + HEVC Main444 + H.264 + 10-bit HDR,
    /// up to 4K@144Hz / 1080p@240Hz.
    pub const fn apple_silicon_m3_plus_client() -> Self {
        Self {
            hw_av1: true,
            hw_hevc: true,
            hw_h264: true,
            hw_yuv444_av1: false,
            hw_yuv444_hevc: true,
            hw_yuv444_h264: false,
            hw_10bit_hdr: true,
            max_width: 3840,
            max_height: 2160,
            max_fps: 240,
            supports_ltr: true,
            av1_encode_us: None,
        }
    }

    /// Typical Android flagship SoC (Snapdragon / Dimensity): HW AV1/HEVC/H.264 4:2:0 only,
    /// NO hardware 4:4:4 decode.
    pub const fn android_soc_420_only() -> Self {
        Self {
            hw_av1: true,
            hw_hevc: true,
            hw_h264: true,
            hw_yuv444_av1: false,
            hw_yuv444_hevc: false,
            hw_yuv444_h264: false,
            hw_10bit_hdr: true,
            max_width: 3840,
            max_height: 2160,
            max_fps: 144,
            supports_ltr: true,
            av1_encode_us: None,
        }
    }

    /// Legacy hardware peer supporting only H.264 4:2:0 (`<= 1080p@60`).
    pub const fn legacy_h264_only() -> Self {
        Self {
            hw_av1: false,
            hw_hevc: false,
            hw_h264: true,
            hw_yuv444_av1: false,
            hw_yuv444_hevc: false,
            hw_yuv444_h264: false,
            hw_10bit_hdr: false,
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            supports_ltr: false,
            av1_encode_us: None,
        }
    }

    #[inline]
    pub const fn supports_codec(&self, codec: VideoCodecType) -> bool {
        match codec {
            VideoCodecType::Av1 => {
                if !self.hw_av1 {
                    false
                } else if let Some(us) = self.av1_encode_us {
                    us <= AV1_REALTIME_MAX_ENCODE_US
                } else {
                    true
                }
            }
            VideoCodecType::Hevc => self.hw_hevc,
            VideoCodecType::H264 => self.hw_h264,
        }
    }

    #[inline]
    pub const fn supports_yuv444(&self, codec: VideoCodecType) -> bool {
        if !self.supports_codec(codec) {
            return false;
        }
        match codec {
            VideoCodecType::Av1 => self.hw_yuv444_av1,
            VideoCodecType::Hevc => self.hw_yuv444_hevc,
            VideoCodecType::H264 => self.hw_yuv444_h264,
        }
    }
}

/// Validated high-refresh streaming profile presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighRefreshPreset {
    P1080At60,
    P1080At144,
    P1080At240,
    Uhd4KAt60,
    Uhd4KAt144,
}

impl HighRefreshPreset {
    pub const ALL: [Self; 5] = [
        Self::P1080At60,
        Self::P1080At144,
        Self::P1080At240,
        Self::Uhd4KAt60,
        Self::Uhd4KAt144,
    ];

    #[inline]
    pub const fn dimensions(self) -> (u32, u32) {
        match self {
            Self::P1080At60 | Self::P1080At144 | Self::P1080At240 => (1920, 1080),
            Self::Uhd4KAt60 | Self::Uhd4KAt144 => (3840, 2160),
        }
    }

    #[inline]
    pub const fn fps(self) -> u32 {
        match self {
            Self::P1080At60 | Self::Uhd4KAt60 => 60,
            Self::P1080At144 | Self::Uhd4KAt144 => 144,
            Self::P1080At240 => 240,
        }
    }

    /// Locked slice counts: `4` for 1080p presets, `8` for 4K presets.
    #[inline]
    pub const fn slice_count(self) -> u16 {
        match self {
            Self::P1080At60 | Self::P1080At144 | Self::P1080At240 => DEFAULT_SLICE_COUNT_1080P,
            Self::Uhd4KAt60 | Self::Uhd4KAt144 => DEFAULT_SLICE_COUNT_4K,
        }
    }

    /// Computes `(target_bitrate_kbps, max_bitrate_kbps)` calibrated for `path_profile` and `mode`.
    #[inline]
    pub const fn bitrate_budget_kbps(
        self,
        path_profile: PathProfile,
        mode: EncodingProfileMode,
    ) -> (u32, u32) {
        let (base_target, base_max) = match (self, path_profile) {
            (Self::P1080At60, PathProfile::Lan { .. }) => (20_000, 26_000),
            (Self::P1080At144, PathProfile::Lan { .. }) => (35_000, 50_000),
            (Self::P1080At240, PathProfile::Lan { .. }) => (48_000, 65_000),
            (Self::Uhd4KAt60, PathProfile::Lan { .. }) => (55_000, 75_000),
            (Self::Uhd4KAt144, PathProfile::Lan { .. }) => (85_000, 120_000),
            // WAN P2P budgets capped cleanly for residential broadband uplink stability.
            (Self::P1080At60, PathProfile::WanP2p { .. }) => (12_000, 16_000),
            (Self::P1080At144, PathProfile::WanP2p { .. }) => (20_000, 26_000),
            (Self::P1080At240, PathProfile::WanP2p { .. }) => (24_000, 32_000),
            (Self::Uhd4KAt60, PathProfile::WanP2p { .. }) => (25_000, 32_000),
            (Self::Uhd4KAt144, PathProfile::WanP2p { .. }) => (35_000, 45_000),
        };

        match mode {
            EncodingProfileMode::LowLatencyGaming => (base_target, base_max),
            EncodingProfileMode::OfficeTextSharp => {
                // Slight upward headroom for crisp small-font / syntax-highlighted text edges.
                let t = (base_target * 115) / 100;
                let m = (base_max * 115) / 100;
                (t, m)
            }
        }
    }

    /// Builds and strictly validates an [`EncoderConfig`] + [`ValidatedEncoderPlan`]
    /// with `zero_reorder_delay = true` (0 B-frames) and exact slice/VBV settings.
    pub fn build_validated_plan(
        self,
        codec: VideoCodecType,
        path_profile: PathProfile,
        mode: EncodingProfileMode,
    ) -> Result<ValidatedEncoderPlan, MediaError> {
        let (width, height) = self.dimensions();
        let fps = self.fps();
        let (bitrate_kbps, max_bitrate_kbps) = self.bitrate_budget_kbps(path_profile, mode);
        let enable_ltr = matches!(
            path_profile,
            PathProfile::WanP2p {
                enable_ltr_frames: true,
                ..
            }
        );
        let gdr_period = fps
            .saturating_mul(2)
            .clamp(u32::from(MIN_GDR_PERIOD_FRAMES), u32::from(u16::MAX))
            as u16;

        let config = EncoderConfig {
            width,
            height,
            fps,
            codec,
            pixel_format: PixelFormat::Nv12,
            path_profile,
            profile_mode: mode,
            bitrate_kbps,
            max_bitrate_kbps,
            slice_count: self.slice_count(),
            intra_refresh_period_frames: gdr_period,
            intra_refresh: true,
            zero_reorder_delay: true,
            enable_ltr,
            enable_10bit: false,
        };
        validate_low_latency_config(&config)
    }
}

/// Request parameters fed into [`CodecNegotiator::negotiate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaNegotiationRequest {
    pub desired_width: u32,
    pub desired_height: u32,
    pub desired_fps: u32,
    pub profile_mode: EncodingProfileMode,
    pub path_profile: PathProfile,
    pub prefer_hdr_10bit: bool,
}

impl MediaNegotiationRequest {
    pub const fn from_preset(
        preset: HighRefreshPreset,
        profile_mode: EncodingProfileMode,
        path_profile: PathProfile,
    ) -> Self {
        let (desired_width, desired_height) = preset.dimensions();
        Self {
            desired_width,
            desired_height,
            desired_fps: preset.fps(),
            profile_mode,
            path_profile,
            prefer_hdr_10bit: false,
        }
    }
}

/// Result of `YUV444` negotiation for `EncodingProfileMode::OfficeTextSharp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Yuv444NegotiationOutcome {
    /// `LowLatencyGaming` mode: standard 4:2:0 (`Nv12` or `P010`) selected.
    NotRequested,
    /// Both Host & Client support hardware 4:4:4; `PixelFormat::Yuv444` negotiated directly.
    EnabledHardwareYuv444,
    /// At least one peer lacks hardware 4:4:4 decode/encode; gracefully fell back to
    /// high-bitrate `PixelFormat::Nv12` + `text_sharpen_hint = true` so software decode
    /// is NEVER triggered.
    FallbackHighBitrateNv12WithSharpen,
}

/// Complete negotiated and validated media plan ready to initialize `EncodePipelineScheduler`.
#[derive(Debug, Clone)]
pub struct NegotiatedMediaPlan {
    pub encoder_config: EncoderConfig,
    pub validated_plan: ValidatedEncoderPlan,
    pub selected_codec: VideoCodecType,
    pub selected_pixel_format: PixelFormat,
    pub yuv444_outcome: Yuv444NegotiationOutcome,
    /// Signals client shader to apply crisp text-sharpening / low-QP high-bitrate chroma handling.
    pub text_sharpen_hint: bool,
    pub min_qp: Option<u8>,
    pub max_qp: Option<u8>,
    /// Invariant: always `true` for negotiated plans (never falls back to CPU decode).
    pub hardware_decode_guaranteed: bool,
}

/// Stateless capability negotiator enforcing ZeroBound's hardware-only decode & 0 B-frame laws.
pub struct CodecNegotiator;

impl CodecNegotiator {
    /// Negotiates codec, pixel format, resolution/FPS, slice count, VBV/bitrate, and
    /// `YUV444` / `Nv12+sharpen` text mode between Host (encode) and Client (decode).
    pub fn negotiate(
        host: &PeerMediaCapabilities,
        client: &PeerMediaCapabilities,
        req: &MediaNegotiationRequest,
    ) -> Result<NegotiatedMediaPlan, MediaError> {
        let (selected_codec, selected_pixel_format, yuv444_outcome, text_sharpen_hint, min_qp, max_qp, enable_10bit) =
            match req.profile_mode {
                EncodingProfileMode::OfficeTextSharp => {
                    // First, check if any common hardware codec in priority order supports
                    // hardware 4:4:4 on BOTH Host and Client.
                    if let Some(codec_444) = CODEC_NEGOTIATION_PRIORITY
                        .into_iter()
                        .find(|&c| host.supports_yuv444(c) && client.supports_yuv444(c))
                    {
                        (
                            codec_444,
                            PixelFormat::Yuv444,
                            Yuv444NegotiationOutcome::EnabledHardwareYuv444,
                            false,
                            Some(OFFICE_TEXT_MIN_QP),
                            Some(OFFICE_TEXT_444_MAX_QP),
                            false,
                        )
                    } else {
                        // Graceful fallback: pick highest-priority common hardware 4:2:0 codec
                        // and use high-bitrate NV12 + text_sharpen_hint so CPU decode is NEVER triggered.
                        let codec = Self::select_highest_priority_codec(host, client)?;
                        (
                            codec,
                            PixelFormat::Nv12,
                            Yuv444NegotiationOutcome::FallbackHighBitrateNv12WithSharpen,
                            true,
                            Some(OFFICE_TEXT_MIN_QP),
                            Some(OFFICE_TEXT_420_FALLBACK_MAX_QP),
                            false,
                        )
                    }
                }
                EncodingProfileMode::LowLatencyGaming => {
                    let codec = Self::select_highest_priority_codec(host, client)?;
                    let use_10bit = req.prefer_hdr_10bit
                        && host.hw_10bit_hdr
                        && client.hw_10bit_hdr
                        && codec != VideoCodecType::H264;
                    let fmt = if use_10bit {
                        PixelFormat::P010
                    } else {
                        PixelFormat::Nv12
                    };
                    (
                        codec,
                        fmt,
                        Yuv444NegotiationOutcome::NotRequested,
                        false,
                        None,
                        None,
                        use_10bit,
                    )
                }
            };

        let max_common_w = host.max_width.min(client.max_width);
        let max_common_h = host.max_height.min(client.max_height);
        let max_common_fps = host.max_fps.min(client.max_fps);
        if max_common_w < 2 || max_common_h < 2 || max_common_fps == 0 {
            return Err(MediaError::DecoderInitFailed(
                "no mutually supported hardware resolution/fps".into(),
            ));
        }

        let mut width = req.desired_width.min(max_common_w);
        let mut height = req.desired_height.min(max_common_h);
        if matches!(selected_pixel_format, PixelFormat::Nv12 | PixelFormat::P010) {
            width = (width & !1).max(2);
            height = (height & !1).max(2);
        }
        let fps = req.desired_fps.min(max_common_fps).max(1);

        let (mut bitrate_kbps, mut max_bitrate_kbps) =
            compute_negotiated_bitrate_kbps(width, height, fps, req.path_profile, req.profile_mode);

        // Boost bitrate for high-bitrate NV12 OfficeTextSharp fallback to keep chroma/text crisp
        // without resorting to software 4:4:4 decode.
        if yuv444_outcome == Yuv444NegotiationOutcome::FallbackHighBitrateNv12WithSharpen {
            bitrate_kbps = (bitrate_kbps * 125) / 100;
            max_bitrate_kbps = (max_bitrate_kbps * 125) / 100;
        }

        // AV1 achieves ~15% better compression efficiency than HEVC at equivalent fidelity.
        if selected_codec == VideoCodecType::Av1
            && yuv444_outcome != Yuv444NegotiationOutcome::FallbackHighBitrateNv12WithSharpen
        {
            bitrate_kbps = ((bitrate_kbps * 88) / 100).max(2_000);
            max_bitrate_kbps = ((max_bitrate_kbps * 88) / 100).max(bitrate_kbps);
        }

        let slice_count = recommended_slice_count(width, height);
        let gdr_period = fps
            .saturating_mul(2)
            .clamp(u32::from(MIN_GDR_PERIOD_FRAMES), u32::from(u16::MAX))
            as u16;
        let enable_ltr = host.supports_ltr
            && client.supports_ltr
            && matches!(
                req.path_profile,
                PathProfile::WanP2p {
                    enable_ltr_frames: true,
                    ..
                }
            );

        let encoder_config = EncoderConfig {
            width,
            height,
            fps,
            codec: selected_codec,
            pixel_format: selected_pixel_format,
            path_profile: req.path_profile,
            profile_mode: req.profile_mode,
            bitrate_kbps,
            max_bitrate_kbps,
            slice_count,
            intra_refresh_period_frames: gdr_period,
            intra_refresh: true,
            zero_reorder_delay: true,
            enable_ltr,
            enable_10bit,
        };

        let validated_plan = validate_low_latency_config(&encoder_config)?;

        Ok(NegotiatedMediaPlan {
            encoder_config: validated_plan.normalized.clone(),
            validated_plan,
            selected_codec,
            selected_pixel_format,
            yuv444_outcome,
            text_sharpen_hint,
            min_qp,
            max_qp,
            hardware_decode_guaranteed: true,
        })
    }

    fn select_highest_priority_codec(
        host: &PeerMediaCapabilities,
        client: &PeerMediaCapabilities,
    ) -> Result<VideoCodecType, MediaError> {
        CODEC_NEGOTIATION_PRIORITY
            .into_iter()
            .find(|&codec| host.supports_codec(codec) && client.supports_codec(codec))
            .ok_or_else(|| {
                MediaError::DecoderInitFailed(
                    "no mutually supported hardware video codec (AV1/HEVC/H.264)".into(),
                )
            })
    }
}

fn compute_negotiated_bitrate_kbps(
    width: u32,
    height: u32,
    fps: u32,
    path_profile: PathProfile,
    mode: EncodingProfileMode,
) -> (u32, u32) {
    let preset = if width > 1920 || height > 1080 {
        if fps >= 100 {
            HighRefreshPreset::Uhd4KAt144
        } else {
            HighRefreshPreset::Uhd4KAt60
        }
    } else if fps >= 200 {
        HighRefreshPreset::P1080At240
    } else if fps >= 100 {
        HighRefreshPreset::P1080At144
    } else {
        HighRefreshPreset::P1080At60
    };
    preset.bitrate_budget_kbps(path_profile, mode)
}
