//! `EncodePipelineScheduler` & `LtrStateTracker`.
//!
//! Coordinates zero-copy `HardwareVideoEncoder` slice-level emission, GDR intra-refresh
//! waves, 2-slot Long-Term Reference (LTR) ping-pong tracking with instant RPSI fallback
//! recovery (zero IDR spike), and dynamic `PathProfile` (`Lan` vs `WanP2p`) switching.

use crate::contract::{
    CPU_FALLBACK_MAX_THREADS, EncodedSlicePacket, EncoderConfig, HardwareVideoEncoder,
    LtrRecoveryHint,
};
use crate::imp::config_guard::{
    DEFAULT_GDR_CYCLE_FRAMES_LAN, DEFAULT_GDR_CYCLE_FRAMES_WAN, GdrWaveProgress,
    SoftwareFallbackLimiter, ValidatedEncoderPlan, compute_wan_max_frame_bytes,
    validate_low_latency_config,
};
use zb_capture::{CapturedFrame, MediaError};
use zb_proto::PathProfile;

/// Number of ping-pong LTR reference slots maintained by the encoder (`Slot 0` & `Slot 1`).
pub const LTR_SLOT_COUNT: usize = 2;

/// Default interval between periodic LTR frame markings (30 frames).
pub const DEFAULT_LTR_MARK_INTERVAL_FRAMES: u64 = 30;

/// State of a single Long-Term Reference slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LtrSlotState {
    pub slot_id: u8,
    pub marked_frame_id: Option<u64>,
    pub acked_frame_id: Option<u64>,
    pub valid: bool,
}

/// Recovery decision chosen when a client reports a corrupted frame via RPSI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    None,
    /// Instant zero-IDR recovery referencing an acknowledged LTR slot.
    UseLtrFallback(LtrRecoveryHint),
    /// Tier-3 emergency IDR fallback used ONLY when no valid acknowledged LTR slot exists.
    FallbackEmergencyIdr,
}

/// Tracks 2-slot ping-pong LTR state and RPSI fallback recovery without heap allocation.
#[derive(Debug, Clone)]
pub struct LtrStateTracker {
    enabled: bool,
    mark_interval_frames: u64,
    frames_since_last_mark: u64,
    next_mark_slot: u8,
    slots: [LtrSlotState; LTR_SLOT_COUNT],
    pending_recovery: Option<LtrRecoveryHint>,
    emergency_idr_pending: bool,
    ltr_recoveries_triggered: u64,
    emergency_idrs_triggered: u64,
}

impl LtrStateTracker {
    pub fn new(enabled: bool, mark_interval_frames: u64) -> Self {
        Self {
            enabled,
            mark_interval_frames: mark_interval_frames.max(1),
            frames_since_last_mark: 0,
            next_mark_slot: 0,
            slots: [
                LtrSlotState {
                    slot_id: 0,
                    marked_frame_id: None,
                    acked_frame_id: None,
                    valid: false,
                },
                LtrSlotState {
                    slot_id: 1,
                    marked_frame_id: None,
                    acked_frame_id: None,
                    valid: false,
                },
            ],
            pending_recovery: None,
            emergency_idr_pending: false,
            ltr_recoveries_triggered: 0,
            emergency_idrs_triggered: 0,
        }
    }

    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            if !enabled {
                self.invalidate_all();
            }
        }
    }

    pub fn invalidate_all(&mut self) {
        for slot in &mut self.slots {
            slot.marked_frame_id = None;
            slot.acked_frame_id = None;
            slot.valid = false;
        }
        self.frames_since_last_mark = 0;
        self.next_mark_slot = 0;
        self.pending_recovery = None;
    }

    pub fn slot_state(&self, slot: u8) -> Option<LtrSlotState> {
        self.slots.get(usize::from(slot)).copied()
    }

    pub const fn recovery_counts(&self) -> (u64, u64) {
        (self.ltr_recoveries_triggered, self.emergency_idrs_triggered)
    }

    /// Decides whether the upcoming frame should be marked into an LTR slot.
    ///
    /// Preserves an already-acknowledged slot when selecting the target slot so that
    /// an active recovery baseline is never clobbered before the peer acknowledges
    /// the alternate slot.
    pub fn select_mark_slot_for_frame(&mut self, frame_id: u64, is_idr: bool) -> Option<u8> {
        if !self.enabled {
            return None;
        }

        let no_slot_marked = self.slots.iter().all(|s| s.marked_frame_id.is_none());
        let should_mark =
            is_idr || no_slot_marked || self.frames_since_last_mark >= self.mark_interval_frames;

        if !should_mark {
            self.frames_since_last_mark = self.frames_since_last_mark.saturating_add(1);
            return None;
        }

        let chosen_idx = self.pick_safe_mark_slot(is_idr);
        let slot = &mut self.slots[chosen_idx];
        slot.marked_frame_id = Some(frame_id);
        slot.acked_frame_id = None;
        slot.valid = false;

        self.frames_since_last_mark = 0;
        self.next_mark_slot = ((chosen_idx + 1) % LTR_SLOT_COUNT) as u8;
        Some(chosen_idx as u8)
    }

    /// Records client acknowledgement (`ACK_LTR`) that `frame_id` in `slot` was
    /// decoded cleanly and is safe to reference in future RPSI fallback frames.
    pub fn on_ltr_ack(&mut self, frame_id: u64, slot: u8) -> bool {
        let Some(entry) = self.slots.get_mut(usize::from(slot)) else {
            return false;
        };
        if entry.marked_frame_id == Some(frame_id) {
            entry.acked_frame_id = Some(frame_id);
            entry.valid = true;
            true
        } else {
            false
        }
    }

    /// Processes a client `RPSI` [`LtrRecoveryHint`] and schedules either an instant
    /// LTR-referenced P-frame (no IDR spike) or a last-resort emergency IDR if no
    /// acknowledged LTR slot is available.
    pub fn on_rpsi_recovery_hint(&mut self, hint: LtrRecoveryHint) -> RecoveryAction {
        if !self.enabled {
            self.emergency_idr_pending = true;
            return RecoveryAction::FallbackEmergencyIdr;
        }

        // 1. Exact requested slot match.
        if let Some(slot) = self.slots.get(usize::from(hint.fallback_ltr_slot)) {
            if slot.valid && slot.acked_frame_id == Some(hint.fallback_ltr_frame_id) {
                self.pending_recovery = Some(hint);
                return RecoveryAction::UseLtrFallback(hint);
            }
        }

        // 2. Fallback to the newest acknowledged valid slot older than `corrupted_frame_id`.
        let best_alt = self
            .slots
            .iter()
            .filter_map(|s| {
                if s.valid {
                    s.acked_frame_id
                        .filter(|&fid| fid < hint.corrupted_frame_id)
                        .map(|fid| (s.slot_id, fid))
                } else {
                    None
                }
            })
            .max_by_key(|&(_, fid)| fid);

        if let Some((alt_slot, alt_frame_id)) = best_alt {
            let adjusted = LtrRecoveryHint {
                corrupted_frame_id: hint.corrupted_frame_id,
                fallback_ltr_frame_id: alt_frame_id,
                fallback_ltr_slot: alt_slot,
            };
            self.pending_recovery = Some(adjusted);
            return RecoveryAction::UseLtrFallback(adjusted);
        }

        // 3. No valid acknowledged LTR slot exists — escalate to tier-3 emergency IDR.
        self.emergency_idr_pending = true;
        RecoveryAction::FallbackEmergencyIdr
    }

    /// Consumes any pending recovery instruction for the frame currently being encoded.
    pub fn take_pending_recovery(&mut self) -> (Option<LtrRecoveryHint>, bool) {
        let hint = self.pending_recovery.take();
        let emergency_idr = self.emergency_idr_pending;
        self.emergency_idr_pending = false;

        if hint.is_some() {
            self.ltr_recoveries_triggered = self.ltr_recoveries_triggered.saturating_add(1);
        }
        if emergency_idr {
            self.emergency_idrs_triggered = self.emergency_idrs_triggered.saturating_add(1);
        }

        (hint, emergency_idr)
    }

    fn pick_safe_mark_slot(&self, is_idr: bool) -> usize {
        if is_idr {
            return 0;
        }
        let s0 = &self.slots[0];
        let s1 = &self.slots[1];
        // Never overwrite the only valid acknowledged slot if the other slot is free/unacked.
        match (s0.valid, s1.valid) {
            (true, false) => 1,
            (false, true) => 0,
            (true, true) => {
                // Overwrite the older acknowledged slot so the newer baseline remains intact.
                if s0.acked_frame_id <= s1.acked_frame_id {
                    0
                } else {
                    1
                }
            }
            (false, false) => usize::from(self.next_mark_slot) % LTR_SLOT_COUNT,
        }
    }
}

/// Summary of a scheduled frame encoding pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledFrameOutcome {
    pub frame_id: u64,
    pub slices_emitted: u16,
    pub was_idr: bool,
    pub was_gdr_refresh: bool,
    pub ltr_marked_slot: Option<u8>,
    pub used_ltr_recovery: Option<LtrRecoveryHint>,
}

/// Aggregate counters maintained by [`EncodePipelineScheduler`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SchedulerStats {
    pub encoded_frames: u64,
    pub emitted_slices: u64,
    pub idr_frames: u64,
    pub gdr_refresh_frames: u64,
    pub ltr_recovery_frames: u64,
}

/// Coordinates slice-level hardware encoding, GDR intra-refresh wave state,
/// 2-slot LTR recovery, and dynamic `PathProfile` (`Lan` <-> `WanP2p`) switching.
pub struct EncodePipelineScheduler<E: HardwareVideoEncoder> {
    encoder: E,
    config: EncoderConfig,
    validated_plan: ValidatedEncoderPlan,
    gdr_wave: GdrWaveProgress,
    ltr: LtrStateTracker,
    force_next_idr: bool,
    stats: SchedulerStats,
}

impl<E: HardwareVideoEncoder> EncodePipelineScheduler<E> {
    /// Validates `config`, applies [`SoftwareFallbackLimiter`] if needed, and
    /// initializes the underlying [`HardwareVideoEncoder`].
    pub fn new(mut encoder: E, config: EncoderConfig) -> Result<Self, MediaError> {
        let plan = validate_low_latency_config(&config)?;
        let limiter = SoftwareFallbackLimiter::locked_defaults();
        let limited = limiter.apply(encoder.backend(), &plan.normalized, CPU_FALLBACK_MAX_THREADS);

        // Re-validate post-clamp config so the plan matches exact effective encoder settings.
        let effective_plan = validate_low_latency_config(&limited.config)?;
        encoder.init_pipeline(&effective_plan.normalized)?;

        let enable_ltr = effective_plan.normalized.enable_ltr
            || matches!(
                effective_plan.normalized.path_profile,
                PathProfile::WanP2p {
                    enable_ltr_frames: true,
                    ..
                }
            );

        let gdr_wave = GdrWaveProgress::new(
            effective_plan.normalized.intra_refresh,
            effective_plan.normalized.intra_refresh_period_frames,
            effective_plan.gdr_cycle_frames,
        );
        let ltr = LtrStateTracker::new(enable_ltr, DEFAULT_LTR_MARK_INTERVAL_FRAMES);

        Ok(Self {
            encoder,
            config: effective_plan.normalized.clone(),
            validated_plan: effective_plan,
            gdr_wave,
            ltr,
            force_next_idr: true,
            stats: SchedulerStats::default(),
        })
    }

    pub const fn config(&self) -> &EncoderConfig {
        &self.config
    }

    pub const fn validated_plan(&self) -> &ValidatedEncoderPlan {
        &self.validated_plan
    }

    pub const fn path_profile(&self) -> PathProfile {
        self.config.path_profile
    }

    pub const fn ltr_tracker(&self) -> &LtrStateTracker {
        &self.ltr
    }

    pub const fn gdr_wave(&self) -> &GdrWaveProgress {
        &self.gdr_wave
    }

    pub const fn stats(&self) -> SchedulerStats {
        self.stats
    }

    pub fn encoder(&self) -> &E {
        &self.encoder
    }

    pub fn encoder_mut(&mut self) -> &mut E {
        &mut self.encoder
    }

    /// Acknowledges an LTR-marked frame received and decoded cleanly by the client.
    pub fn on_ltr_ack(&mut self, frame_id: u64, slot: u8) -> bool {
        self.ltr.on_ltr_ack(frame_id, slot)
    }

    /// Feeds a reverse-channel RPSI [`LtrRecoveryHint`] into the scheduler.
    pub fn on_ltr_recovery_hint(&mut self, hint: LtrRecoveryHint) -> RecoveryAction {
        self.ltr.on_rpsi_recovery_hint(hint)
    }

    /// Requests a single emergency IDR on the next frame (e.g., resolution change
    /// or total link disruption) and invalidates previous LTR slots.
    pub fn request_emergency_idr(&mut self) {
        self.force_next_idr = true;
        self.ltr.invalidate_all();
    }

    /// Triggers an accelerated GDR refresh wave without emitting a large IDR frame.
    pub fn trigger_accelerated_gdr(&mut self) {
        self.gdr_wave.trigger_accelerated_wave();
    }

    /// Dynamically switches between `PathProfile::Lan` and `PathProfile::WanP2p`,
    /// adjusting VBV / `max_frame_bytes`, GDR sweep cadence, and LTR activation live.
    ///
    /// Strictly atomic: `self.config.path_profile`, GDR, LTR, and `validated_plan` are
    /// mutated ONLY after both `encoder.switch_path_profile` and `encoder.reconfigure_bitrate`
    /// succeed. On `reconfigure_bitrate` failure, the encoder is rolled back to the prior profile.
    pub fn switch_path_profile(&mut self, profile: PathProfile) -> Result<(), MediaError> {
        let prev_profile = self.config.path_profile;
        let mut candidate_config = self.config.clone();
        candidate_config.path_profile = profile;
        let candidate_plan = validate_low_latency_config(&candidate_config)?;

        let (max_frame_bytes, gdr_cycle, enable_ltr) = match profile {
            PathProfile::Lan { .. } => (
                None,
                DEFAULT_GDR_CYCLE_FRAMES_LAN,
                candidate_config.enable_ltr,
            ),
            PathProfile::WanP2p {
                enable_ltr_frames, ..
            } => (
                Some(compute_wan_max_frame_bytes(
                    candidate_config.bitrate_kbps,
                    candidate_config.fps,
                )),
                DEFAULT_GDR_CYCLE_FRAMES_WAN,
                enable_ltr_frames,
            ),
        };

        self.encoder.switch_path_profile(profile)?;
        if let Err(err) = self.encoder.reconfigure_bitrate(
            candidate_config.bitrate_kbps,
            candidate_config.max_bitrate_kbps,
            max_frame_bytes,
        ) {
            let _ = self.encoder.switch_path_profile(prev_profile);
            return Err(err);
        }

        self.config.path_profile = profile;
        self.gdr_wave.set_cycle_frames(gdr_cycle);
        self.ltr.set_enabled(enable_ltr);
        self.validated_plan = candidate_plan;
        Ok(())
    }

    /// Updates target and max bitrate while preserving `PathProfile` frame-size caps.
    pub fn reconfigure_bitrate(
        &mut self,
        target_kbps: u32,
        max_kbps: u32,
    ) -> Result<(), MediaError> {
        if target_kbps == 0 || max_kbps < target_kbps {
            return Err(MediaError::EncoderInitFailed(format!(
                "invalid bitrate update: target={target_kbps} kbps, max={max_kbps} kbps"
            )));
        }

        let mut candidate_config = self.config.clone();
        candidate_config.bitrate_kbps = target_kbps;
        candidate_config.max_bitrate_kbps = max_kbps;
        let candidate_plan = validate_low_latency_config(&candidate_config)?;

        let max_frame_bytes = match self.config.path_profile {
            PathProfile::Lan { .. } => None,
            PathProfile::WanP2p { .. } => {
                Some(compute_wan_max_frame_bytes(target_kbps, self.config.fps))
            }
        };

        self.encoder
            .reconfigure_bitrate(target_kbps, max_kbps, max_frame_bytes)?;
        self.config.bitrate_kbps = target_kbps;
        self.config.max_bitrate_kbps = max_kbps;
        self.validated_plan = candidate_plan;
        Ok(())
    }

    /// Encodes a single captured GPU frame with slice-level immediate forwarding,
    /// GDR wave stamping, and LTR slot marking / RPSI fallback recovery.
    pub fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        on_slice: &mut dyn FnMut(EncodedSlicePacket),
    ) -> Result<ScheduledFrameOutcome, MediaError> {
        let (ltr_recovery, emergency_idr) = self.ltr.take_pending_recovery();
        let force_idr = self.force_next_idr || emergency_idr;
        let frame_id = frame.timestamp.frame_seq;

        let mark_ltr_slot = self.ltr.select_mark_slot_for_frame(frame_id, force_idr);
        let gdr_step = self.gdr_wave.advance(force_idr);
        let is_gdr = gdr_step.is_some();

        let mut slices_emitted: u16 = 0;
        let mut saw_idr = force_idr;

        self.encoder.encode_zero_copy(
            frame,
            force_idr,
            mark_ltr_slot,
            ltr_recovery,
            &mut |mut slice| {
                slices_emitted = slices_emitted.saturating_add(1);
                if slice.is_idr {
                    saw_idr = true;
                }
                if is_gdr && !slice.is_idr {
                    slice.is_gdr_intra_refresh = true;
                }
                if slice.ltr_marked_slot.is_none() {
                    slice.ltr_marked_slot = mark_ltr_slot;
                }
                on_slice(slice);
            },
        )?;

        self.force_next_idr = false;
        self.stats.encoded_frames = self.stats.encoded_frames.saturating_add(1);
        self.stats.emitted_slices = self.stats.emitted_slices.saturating_add(u64::from(slices_emitted));
        if saw_idr {
            self.stats.idr_frames = self.stats.idr_frames.saturating_add(1);
        }
        if is_gdr {
            self.stats.gdr_refresh_frames = self.stats.gdr_refresh_frames.saturating_add(1);
        }
        if ltr_recovery.is_some() {
            self.stats.ltr_recovery_frames = self.stats.ltr_recovery_frames.saturating_add(1);
        }

        Ok(ScheduledFrameOutcome {
            frame_id,
            slices_emitted,
            was_idr: saw_idr,
            was_gdr_refresh: is_gdr,
            ltr_marked_slot: mark_ltr_slot,
            used_ltr_recovery: ltr_recovery,
        })
    }
}
