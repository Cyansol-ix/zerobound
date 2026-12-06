use zb_proto::{AEAD_TAG_BYTES, INITIAL_UDP_MTU_PAYLOAD, OuterHeader, VideoPacketHeader};

/// Emergency fallback payload MTU when `1200 B` triggers blackhole drops on tunnelled WAN paths.
pub const PMTUD_FALLBACK_MTU: usize = 1120;
/// Conservative initial UDP payload MTU guaranteed fragment-free even over IPv6 1280B links.
pub const PMTUD_BASE_MTU: usize = INITIAL_UDP_MTU_PAYLOAD; // 1200
/// First upward DPLPMTUD step (`1360 B`).
pub const PMTUD_STEP1_MTU: usize = 1360;
/// Maximum DPLPMTUD target (`1400 B`).
pub const PMTUD_MAX_MTU: usize = 1400;

/// Minimum stable session dwell time before probing above `1200 B` (`2000 ms` per §5.6.1).
pub const PMTUD_STABLE_WAIT_MS: u64 = 2_000;
/// Consecutive probe ACKs required to promote to a higher MTU step (`3` per §5.6.1).
pub const PMTUD_CONFIRM_ACKS: u8 = 3;
/// Consecutive probe timeouts before abandoning a higher step (`2` per §5.6.1).
pub const PMTUD_MAX_PROBE_LOSSES: u8 = 2;
/// Default interval between upward probe transmissions (`250 ms`).
pub const PMTUD_PROBE_INTERVAL_MS: u64 = 250;
/// Timeout after which an unacknowledged probe is treated as lost (`500 ms`).
pub const PMTUD_PROBE_TIMEOUT_MS: u64 = 500;

/// Fixed non-video overhead per UDP datagram: `12B OuterHeader + 16B AEAD Tag + 24B VideoPacketHeader = 52B`.
const VIDEO_OVERHEAD_BYTES: usize =
    core::mem::size_of::<OuterHeader>() + AEAD_TAG_BYTES + core::mem::size_of::<VideoPacketHeader>();

/// RFC 8899 DPLPMTUD state machine stages per §5.6.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PmtudState {
    Base1200,
    Probe1360,
    Active1360,
    Probe1400,
    Active1400,
    Locked1200,
    Locked1360,
    Fallback1120,
}

/// Outbound MTU probe descriptor emitted by [`DplpmtudStateMachine::poll_probe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PmtudProbeRequest {
    pub probe_seq: u32,
    pub probe_size: usize,
}

#[derive(Debug, Clone, Copy)]
struct PendingProbe {
    probe_seq: u32,
    probe_size: usize,
    sent_at_ms: u64,
}

/// RFC 8899 Datagram Packetization Layer Path MTU Discovery (DPLPMTUD) state machine.
///
/// Starts conservatively at `1200 B`, waits `2000 ms` for session stability, then steps
/// `1200 -> 1360 -> 1400 B` (3 consecutive ACKs per step), locks on 2 consecutive probe drops,
/// falls back to `1120 B` on base-MTU blackhole detection, and resets to `1200 B` upon 0-RTT
/// path migration.
#[derive(Debug, Clone)]
pub struct DplpmtudStateMachine {
    state: PmtudState,
    active_mtu: usize,
    session_start_ms: u64,
    next_probe_seq: u32,
    consecutive_acks: u8,
    consecutive_losses: u8,
    last_probe_sent_ms: u64,
    pending: Option<PendingProbe>,
    stable_wait_ms: u64,
    probe_interval_ms: u64,
    probe_timeout_ms: u64,
}

impl DplpmtudStateMachine {
    pub const fn new(now_ms: u64) -> Self {
        Self {
            state: PmtudState::Base1200,
            active_mtu: PMTUD_BASE_MTU,
            session_start_ms: now_ms,
            next_probe_seq: 1,
            consecutive_acks: 0,
            consecutive_losses: 0,
            last_probe_sent_ms: 0,
            pending: None,
            stable_wait_ms: PMTUD_STABLE_WAIT_MS,
            probe_interval_ms: PMTUD_PROBE_INTERVAL_MS,
            probe_timeout_ms: PMTUD_PROBE_TIMEOUT_MS,
        }
    }

    /// Configures custom timing intervals (useful for fast deterministic simulation tests).
    pub const fn with_timings(
        mut self,
        stable_wait_ms: u64,
        probe_interval_ms: u64,
        probe_timeout_ms: u64,
    ) -> Self {
        self.stable_wait_ms = stable_wait_ms;
        self.probe_interval_ms = probe_interval_ms;
        self.probe_timeout_ms = probe_timeout_ms;
        self
    }

    #[inline]
    pub const fn state(&self) -> PmtudState {
        self.state
    }

    #[inline]
    pub const fn active_mtu(&self) -> usize {
        self.active_mtu
    }

    /// Returns the maximum safe `0x01` video slice net payload bytes for the active MTU
    /// (`1148 B` at `1200 B` base MTU, `1308 B` at `1360 B`, `1348 B` at `1400 B`, `1068 B` at `1120 B`).
    #[inline]
    pub const fn max_video_slice_payload(&self) -> usize {
        self.active_mtu.saturating_sub(VIDEO_OVERHEAD_BYTES)
    }

    /// Advances timers and returns a [`PmtudProbeRequest`] when a padded `0x05` probe should be sent.
    pub fn poll_probe(&mut self, now_ms: u64) -> Option<PmtudProbeRequest> {
        // Check if an in-flight probe timed out first.
        if let Some(p) = self.pending {
            if now_ms.saturating_sub(p.sent_at_ms) >= self.probe_timeout_ms {
                self.on_probe_timeout(p.probe_seq, now_ms);
            } else {
                return None;
            }
        }

        // Transition from Base1200 -> Probe1360 once the session has been stable for >= stable_wait_ms.
        if self.state == PmtudState::Base1200 {
            if now_ms.saturating_sub(self.session_start_ms) < self.stable_wait_ms {
                return None;
            }
            self.state = PmtudState::Probe1360;
            self.consecutive_acks = 0;
            self.consecutive_losses = 0;
        } else if self.state == PmtudState::Active1360 {
            self.state = PmtudState::Probe1400;
            self.consecutive_acks = 0;
            self.consecutive_losses = 0;
        }

        let target_size = match self.state {
            PmtudState::Probe1360 => PMTUD_STEP1_MTU,
            PmtudState::Probe1400 => PMTUD_MAX_MTU,
            PmtudState::Base1200
            | PmtudState::Active1360
            | PmtudState::Active1400
            | PmtudState::Locked1200
            | PmtudState::Locked1360
            | PmtudState::Fallback1120 => return None,
        };

        if self.last_probe_sent_ms > 0
            && now_ms.saturating_sub(self.last_probe_sent_ms) < self.probe_interval_ms
        {
            return None;
        }

        let probe_seq = self.next_probe_seq;
        self.next_probe_seq = self.next_probe_seq.wrapping_add(1).max(1);
        self.last_probe_sent_ms = now_ms;
        self.pending = Some(PendingProbe {
            probe_seq,
            probe_size: target_size,
            sent_at_ms: now_ms,
        });

        Some(PmtudProbeRequest {
            probe_seq,
            probe_size: target_size,
        })
    }

    /// Processes an ACK for a previously emitted probe. Returns `Some(new_active_mtu)` if a
    /// promotion just occurred.
    pub fn on_probe_ack(&mut self, probe_seq: u32, probe_size: usize, _now_ms: u64) -> Option<usize> {
        let pending = self.pending?;
        if pending.probe_seq != probe_seq || pending.probe_size != probe_size {
            return None;
        }
        self.pending = None;
        self.consecutive_losses = 0;
        self.consecutive_acks = self.consecutive_acks.saturating_add(1);

        if self.consecutive_acks < PMTUD_CONFIRM_ACKS {
            return None;
        }

        self.consecutive_acks = 0;
        match self.state {
            PmtudState::Probe1360 if probe_size == PMTUD_STEP1_MTU => {
                self.state = PmtudState::Active1360;
                self.active_mtu = PMTUD_STEP1_MTU;
                Some(self.active_mtu)
            }
            PmtudState::Probe1400 if probe_size == PMTUD_MAX_MTU => {
                self.state = PmtudState::Active1400;
                self.active_mtu = PMTUD_MAX_MTU;
                Some(self.active_mtu)
            }
            _ => None,
        }
    }

    /// Processes a probe timeout/loss. After 2 consecutive losses, locks the previous safe MTU.
    pub fn on_probe_timeout(&mut self, probe_seq: u32, _now_ms: u64) -> Option<usize> {
        let pending = self.pending?;
        if pending.probe_seq != probe_seq {
            return None;
        }
        self.pending = None;
        self.consecutive_acks = 0;
        self.consecutive_losses = self.consecutive_losses.saturating_add(1);

        if self.consecutive_losses < PMTUD_MAX_PROBE_LOSSES {
            return None;
        }

        self.consecutive_losses = 0;
        match self.state {
            PmtudState::Probe1360 => {
                self.state = PmtudState::Locked1200;
                self.active_mtu = PMTUD_BASE_MTU;
                Some(self.active_mtu)
            }
            PmtudState::Probe1400 => {
                self.state = PmtudState::Locked1360;
                self.active_mtu = PMTUD_STEP1_MTU;
                Some(self.active_mtu)
            }
            _ => None,
        }
    }

    /// Invoked when sustained blackhole packet loss is detected on full-sized media packets.
    /// Steps down safely: `1400 -> 1360 -> 1200 -> 1120 B`, returning the new active MTU.
    pub fn on_data_blackhole_suspected(&mut self, _now_ms: u64) -> usize {
        self.pending = None;
        self.consecutive_acks = 0;
        self.consecutive_losses = 0;

        match self.state {
            PmtudState::Active1400 | PmtudState::Probe1400 => {
                self.state = PmtudState::Locked1360;
                self.active_mtu = PMTUD_STEP1_MTU;
            }
            PmtudState::Active1360 | PmtudState::Locked1360 => {
                self.state = PmtudState::Locked1200;
                self.active_mtu = PMTUD_BASE_MTU;
            }
            PmtudState::Base1200
            | PmtudState::Probe1360
            | PmtudState::Locked1200
            | PmtudState::Fallback1120 => {
                self.state = PmtudState::Fallback1120;
                self.active_mtu = PMTUD_FALLBACK_MTU;
            }
        }
        self.active_mtu
    }

    /// Resets DPLPMTUD back to `Base1200` on 0-RTT path migration (`Wi-Fi <-> 5G` or Relay->P2P)
    /// per §5.6.1 so the new route's real PMTU is discovered cleanly.
    pub fn on_path_migrated(&mut self, now_ms: u64) {
        self.state = PmtudState::Base1200;
        self.active_mtu = PMTUD_BASE_MTU;
        self.session_start_ms = now_ms;
        self.consecutive_acks = 0;
        self.consecutive_losses = 0;
        self.last_probe_sent_ms = 0;
        self.pending = None;
    }
}
