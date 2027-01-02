//! Live `PathProfile::Lan` <-> `PathProfile::WanP2p` A/V coordinator (`WanAvCoordinator`).
//!
//! Atomically coordinates video encoder path transitions (LTR cadence, GDR rolling
//! intra-refresh, VBV tightening, and `max_frame_bytes` uplink bufferbloat capping)
//! together with paired audio profile directives (`5 ms` LAN `0..4 ms` jitter vs
//! `10 ms` WAN P2P + In-Band FEC + `>= 5%` loss floor + `2..15 ms` jitter buffer).

use crate::contract::HardwareVideoEncoder;
use crate::imp::scheduler::EncodePipelineScheduler;
use zb_capture::MediaError;
use zb_proto::{CGNAT_KEEPALIVE_INTERVAL_SEC, PathProfile};

/// Minimum packet-loss floor (`5%` = `50` permille) enforced on `PathProfile::WanP2p` audio.
pub const WAN_AUDIO_LOSS_FLOOR_PERMILLE: u16 = 50;

/// LAN minimal jitter buffer bounds (`0..=4 ms`).
pub const LAN_AUDIO_JITTER_MIN_MS: u16 = 0;
pub const LAN_AUDIO_JITTER_MAX_MS: u16 = 4;

/// WAN P2P elastic jitter buffer bounds (`2..=15 ms`).
pub const WAN_AUDIO_JITTER_MIN_FLOOR_MS: u16 = 2;
pub const WAN_AUDIO_JITTER_MAX_CEIL_MS: u16 = 15;

/// Minimum residential WAN uplink bitrate floor (`2 Mbps`) to prevent encoder starvation.
pub const MIN_WAN_UPLINK_CAP_KBPS: u32 = 2_000;

/// Paired audio subsystem directive derived deterministically from a [`PathProfile`].
///
/// Decoupled from `zb-audio` crate internals so `zb-codec` and orchestration layers can
/// dispatch synchronized audio/video transitions without circular dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairedAudioProfileDirective {
    /// Opus frame length in milliseconds (`5 ms` on LAN, `10 ms` on WAN P2P).
    pub frame_duration_ms: u8,
    /// Enables LBRR In-Band FEC (`true` on WAN P2P, `false` on zero-loss LAN).
    pub enable_inband_fec: bool,
    /// Minimum packet-loss hint floor in permille (`0` on LAN, `>= 50` on WAN P2P).
    pub loss_floor_permille: u16,
    /// Minimum adaptive jitter buffer depth in milliseconds (`0` on LAN, `2..=15` on WAN P2P).
    pub jitter_min_ms: u16,
    /// Maximum adaptive jitter buffer depth in milliseconds (`4` on LAN, `min..=15` on WAN P2P).
    pub jitter_max_ms: u16,
    /// Recommended `0x02` packet-level redundancy count (`0` on LAN, `1` on WAN P2P).
    pub recommended_red_count: u8,
    /// CGNAT pinhole keepalive interval in seconds (`None` on LAN, `Some(15)` on WAN P2P).
    pub nat_keepalive_sec: Option<u16>,
}

impl PairedAudioProfileDirective {
    /// Computes the exact paired audio directive for `profile`.
    pub const fn for_path_profile(profile: PathProfile) -> Self {
        match profile {
            PathProfile::Lan { .. } => Self {
                frame_duration_ms: 5,
                enable_inband_fec: false,
                loss_floor_permille: 0,
                jitter_min_ms: LAN_AUDIO_JITTER_MIN_MS,
                jitter_max_ms: LAN_AUDIO_JITTER_MAX_MS,
                recommended_red_count: 0,
                nat_keepalive_sec: None,
            },
            PathProfile::WanP2p {
                jitter_buffer_min_ms,
                jitter_buffer_max_ms,
                nat_keepalive_sec,
                ..
            } => {
                let min_ms = if jitter_buffer_min_ms < WAN_AUDIO_JITTER_MIN_FLOOR_MS {
                    WAN_AUDIO_JITTER_MIN_FLOOR_MS
                } else if jitter_buffer_min_ms > WAN_AUDIO_JITTER_MAX_CEIL_MS {
                    WAN_AUDIO_JITTER_MAX_CEIL_MS
                } else {
                    jitter_buffer_min_ms
                };
                let max_ms = if jitter_buffer_max_ms < min_ms {
                    min_ms
                } else if jitter_buffer_max_ms > WAN_AUDIO_JITTER_MAX_CEIL_MS {
                    WAN_AUDIO_JITTER_MAX_CEIL_MS
                } else {
                    jitter_buffer_max_ms
                };
                let keepalive = if nat_keepalive_sec == 0 {
                    CGNAT_KEEPALIVE_INTERVAL_SEC as u16
                } else {
                    nat_keepalive_sec
                };
                Self {
                    frame_duration_ms: 10,
                    enable_inband_fec: true,
                    loss_floor_permille: WAN_AUDIO_LOSS_FLOOR_PERMILLE,
                    jitter_min_ms: min_ms,
                    jitter_max_ms: max_ms,
                    recommended_red_count: 1,
                    nat_keepalive_sec: Some(keepalive),
                }
            }
        }
    }
}

/// Atomic transition snapshot emitted by [`WanAvCoordinator::apply_path_profile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WanTransitionSummary {
    pub previous_profile: PathProfile,
    pub active_profile: PathProfile,
    pub ltr_enabled: bool,
    pub gdr_enabled: bool,
    pub gdr_cycle_frames: u16,
    pub vbv_buffer_bits: u32,
    pub max_frame_bytes: Option<u32>,
    pub target_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub audio_directive: PairedAudioProfileDirective,
}

/// Coordinates atomic `PathProfile::Lan` <-> `PathProfile::WanP2p` transitions across the
/// video encode scheduler and paired audio subsystem directives.
#[derive(Debug, Clone)]
pub struct WanAvCoordinator {
    active_profile: PathProfile,
    lan_bitrate_kbps: u32,
    lan_max_bitrate_kbps: u32,
    wan_uplink_cap_kbps: u32,
    last_audio_directive: PairedAudioProfileDirective,
    transition_count: u64,
}

impl WanAvCoordinator {
    /// Creates a coordinator with explicit LAN burst bitrates and WAN residential uplink ceiling.
    pub fn new(
        initial_profile: PathProfile,
        lan_bitrate_kbps: u32,
        lan_max_bitrate_kbps: u32,
        wan_uplink_cap_kbps: u32,
    ) -> Self {
        let safe_lan_target = lan_bitrate_kbps.max(MIN_WAN_UPLINK_CAP_KBPS);
        let safe_lan_max = lan_max_bitrate_kbps.max(safe_lan_target);
        let safe_wan_cap = wan_uplink_cap_kbps.max(MIN_WAN_UPLINK_CAP_KBPS);
        Self {
            active_profile: initial_profile,
            lan_bitrate_kbps: safe_lan_target,
            lan_max_bitrate_kbps: safe_lan_max,
            wan_uplink_cap_kbps: safe_wan_cap,
            last_audio_directive: PairedAudioProfileDirective::for_path_profile(initial_profile),
            transition_count: 0,
        }
    }

    /// Constructs a coordinator seeded from an initialized [`EncodePipelineScheduler`].
    pub fn from_scheduler<E: HardwareVideoEncoder>(
        scheduler: &EncodePipelineScheduler<E>,
        wan_uplink_cap_kbps: u32,
    ) -> Self {
        let cfg = scheduler.config();
        Self::new(
            cfg.path_profile,
            cfg.bitrate_kbps,
            cfg.max_bitrate_kbps,
            wan_uplink_cap_kbps,
        )
    }

    #[inline]
    pub const fn active_profile(&self) -> PathProfile {
        self.active_profile
    }

    #[inline]
    pub const fn wan_uplink_cap_kbps(&self) -> u32 {
        self.wan_uplink_cap_kbps
    }

    #[inline]
    pub const fn last_audio_directive(&self) -> PairedAudioProfileDirective {
        self.last_audio_directive
    }

    #[inline]
    pub const fn transition_count(&self) -> u64 {
        self.transition_count
    }

    /// Atomically transitions `scheduler` to `profile`, coupling:
    /// - `WanP2p`: LTR long-term reference cadence, GDR rolling refresh (8-frame cycle),
    ///   tight VBV (`0.75x` frame), uplink-capped bitrate & `max_frame_bytes` bufferbloat
    ///   ceiling, plus `10 ms` audio + In-Band FEC + `>= 50` permille floor + `2..15 ms` jitter.
    /// - `Lan`: high burst headroom (`lan_bitrate_kbps`), uncapped `max_frame_bytes`,
    ///   `1.5x` VBV, 10-frame GDR cycle, plus `5 ms` audio + `0..4 ms` minimal jitter.
    ///
    /// On any encoder error, rolls back `scheduler` cleanly so neither `scheduler` nor
    /// `self` observes a half-applied state.
    pub fn apply_path_profile<E: HardwareVideoEncoder>(
        &mut self,
        scheduler: &mut EncodePipelineScheduler<E>,
        profile: PathProfile,
    ) -> Result<WanTransitionSummary, MediaError> {
        let prev_profile = scheduler.path_profile();
        let prev_target_kbps = scheduler.config().bitrate_kbps;
        let prev_max_kbps = scheduler.config().max_bitrate_kbps;

        let (desired_target_kbps, desired_max_kbps) = self.bitrates_for_profile(profile);

        // Step 1: Switch path profile on the scheduler (atomic on failure inside scheduler).
        scheduler.switch_path_profile(profile)?;

        // Step 2: Reconfigure bitrate to match LAN burst headroom or WAN uplink smoothing cap.
        if desired_target_kbps != prev_target_kbps || desired_max_kbps != prev_max_kbps {
            if let Err(err) = scheduler.reconfigure_bitrate(desired_target_kbps, desired_max_kbps) {
                // Roll back scheduler to previous profile and bitrates so state stays atomic.
                let _ = scheduler.switch_path_profile(prev_profile);
                let _ = scheduler.reconfigure_bitrate(prev_target_kbps, prev_max_kbps);
                return Err(err);
            }
        }

        let audio_directive = PairedAudioProfileDirective::for_path_profile(profile);
        self.active_profile = profile;
        self.last_audio_directive = audio_directive;
        self.transition_count = self.transition_count.saturating_add(1);

        let plan = scheduler.validated_plan();
        Ok(WanTransitionSummary {
            previous_profile: prev_profile,
            active_profile: profile,
            ltr_enabled: scheduler.ltr_tracker().is_enabled(),
            gdr_enabled: scheduler.gdr_wave().is_enabled(),
            gdr_cycle_frames: scheduler.gdr_wave().cycle_frames(),
            vbv_buffer_bits: plan.vbv_buffer_bits,
            max_frame_bytes: plan.max_frame_bytes,
            target_bitrate_kbps: scheduler.config().bitrate_kbps,
            max_bitrate_kbps: scheduler.config().max_bitrate_kbps,
            audio_directive,
        })
    }

    /// Updates the WAN uplink cap from congestion control (GCC/BBR) feedback using fast
    /// drop (`200 ms` responsiveness) and damped upward ramp to prevent QP breathing.
    ///
    /// When currently in `PathProfile::WanP2p`, immediately updates `scheduler` bitrate
    /// and tight `max_frame_bytes`.
    pub fn apply_wan_uplink_estimate<E: HardwareVideoEncoder>(
        &mut self,
        scheduler: &mut EncodePipelineScheduler<E>,
        estimated_uplink_kbps: u32,
    ) -> Result<u32, MediaError> {
        let clamped_est = estimated_uplink_kbps.max(MIN_WAN_UPLINK_CAP_KBPS);
        // Fast downward response (immediate cut to avoid router queue buildup);
        // conservative upward ramp (+25% step toward estimate) to avoid oscillation.
        let smoothed_cap = if clamped_est < self.wan_uplink_cap_kbps {
            clamped_est
        } else {
            let delta = clamped_est - self.wan_uplink_cap_kbps;
            self.wan_uplink_cap_kbps.saturating_add(delta / 4).max(self.wan_uplink_cap_kbps)
        };

        if matches!(scheduler.path_profile(), PathProfile::WanP2p { .. }) {
            let target = self.lan_bitrate_kbps.min(smoothed_cap);
            let max_kbps = ((target as u64 * 12) / 10).min(u32::MAX as u64) as u32;
            scheduler.reconfigure_bitrate(target, max_kbps.max(target))?;
        }
        self.wan_uplink_cap_kbps = smoothed_cap;
        Ok(smoothed_cap)
    }

    /// Adaptive WAN resolution/FPS step-down ladder per technical spec Section 5.2.3:
    /// 1. `< 32 Mbps`: `4K@144 -> 4K@60`
    /// 2. `< 28 Mbps`: `1080p@240 -> 1080p@144`; `< 22 Mbps`: `1080p@144+ -> 1080p@120`
    /// 3. `< 18 Mbps`: `4K@60 -> 1440p@60` or `1080p@120+ -> 1080p@60`
    /// 4. `< 8 Mbps`: `1080p@60 -> 720p@60`
    /// 5. `< 3 Mbps`: drop to `30 fps` (preserve interactive cursor & control channel)
    pub const fn recommend_adaptive_ladder(
        width: u32,
        height: u32,
        fps: u32,
        available_uplink_kbps: u32,
    ) -> (u32, u32, u32) {
        let (mut w, mut h, mut f) = (width, height, fps);

        if available_uplink_kbps < 32_000 && (w > 2560 || h > 1440) && f > 60 {
            f = 60;
        }
        if available_uplink_kbps < 28_000 && w <= 2560 && h <= 1440 && f > 144 {
            f = 144;
        }
        if available_uplink_kbps < 22_000 && w <= 2560 && h <= 1440 && f > 120 {
            f = 120;
        }
        if available_uplink_kbps < 18_000 {
            if w > 2560 || h > 1440 {
                w = 2560;
                h = 1440;
                if f > 60 {
                    f = 60;
                }
            } else if f > 60 {
                f = 60;
            }
        }
        if available_uplink_kbps < 8_000 && (w > 1280 || h > 720) {
            w = 1280;
            h = 720;
            if f > 60 {
                f = 60;
            }
        }
        if available_uplink_kbps < 3_000 && f > 30 {
            f = 30;
        }

        (w, h, f)
    }

    #[inline]
    fn bitrates_for_profile(&self, profile: PathProfile) -> (u32, u32) {
        match profile {
            PathProfile::Lan { .. } => (self.lan_bitrate_kbps, self.lan_max_bitrate_kbps),
            PathProfile::WanP2p { .. } => {
                let target = self.lan_bitrate_kbps.min(self.wan_uplink_cap_kbps);
                let max_kbps = (((target as u64) * 12) / 10)
                    .min(u64::from(self.lan_max_bitrate_kbps))
                    .max(u64::from(target)) as u32;
                (target, max_kbps)
            }
        }
    }
}
