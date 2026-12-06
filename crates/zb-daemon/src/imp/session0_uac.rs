//! Windows Session 0 UAC penetration, WTS session notification supervisor, and secure desktop
//! (`Default <-> Winlogon / UAC / Screensaver`) recovery state machine.
//!
//! Designed for `zb-service.exe` (Session 0, `LocalSystem`):
//! - Tracks `WTS_SESSION_LOGON` / `LOGOFF` / `LOCK` / `UNLOCK` / `CONSOLE_CONNECT` /
//!   `CONSOLE_DISCONNECT` and `Default <-> Winlogon / UAC / Screensaver` switches with **zero
//!   dynamic heap allocations**.
//! - Emits bounded stack-allocated [`DesktopRecoveryPlan`] actions (`OpenInputDesktop` /
//!   `SetThreadDesktop` rebind, capture & input channel rebuild, `\\.\pipe\zerobound-svc-v1` 16B
//!   binary `ZbIpcHeader` control frames, and `SendSAS`) while enforcing the `<= 150 ms` recovery
//!   SLA gate.
//! - Unconditionally forces physical privacy screen exit (`<= 500 ms` safety ceiling) whenever
//!   entering `Winlogon`, `Uac`, `Screensaver`, or handling a `Ctrl+Alt+Del` (SAS) request.

use crate::contract::{
    DaemonError, DesktopKind, PRIVACY_FORCE_RESTORE_MAX_MS, SessionDesktopBridge,
};
use crate::imp::desktop_bridge::{HostDesktopBridge, desktop_kind_from_u8, net_path_from_u8};
use crate::imp::ipc_server::{
    IPC_HEADER_BYTES, SECURE_DESKTOP_FLAG_RESTORE, SECURE_DESKTOP_FLAG_SEND_SAS,
};
use crate::imp::standby_loop::{PrivacyRestoreReason, PrivacyScreenWatchdog};
use zb_proto::{
    IpcMsgType, NetPathType, ProtoError, SliceReader, WIN_SVC_PIPE_NAME, ZbIpcHeader,
    parse_ipc_frame, write_ipc_frame,
};

/// Maximum end-to-end desktop switch recovery budget (`<= 150 ms`).
pub const SESSION0_RECOVERY_SLA_MS: u64 = 150;
/// Maximum end-to-end desktop switch recovery budget in microseconds (`150_000 us`).
pub const SESSION0_RECOVERY_SLA_US: u64 = SESSION0_RECOVERY_SLA_MS * 1_000;
/// Bounded maximum number of recovery actions emitted per desktop/WTS transition.
pub const MAX_RECOVERY_PLAN_ACTIONS: usize = 8;

/// Fixed little-endian binary payload size for `zb-service <-> zb-agent` desktop control frames.
///
/// The first 4 bytes (`desktop_kind`, `net_path_tier`, `flags`) are wire-identical to
/// `SecureDesktopEvtMsg` so `LocalIpcServer::handle_frame(IpcMsgType::SecureDesktopEvt)` remains
/// 100% compatible without JSON or heap allocation.
pub const SVC_DESKTOP_CTRL_PAYLOAD_BYTES: usize = 24;
/// Fixed framed wire size (`16B ZbIpcHeader + 24B SvcDesktopControlPayload`).
pub const SVC_DESKTOP_CTRL_FRAME_BYTES: usize = IPC_HEADER_BYTES + SVC_DESKTOP_CTRL_PAYLOAD_BYTES;

/// Flag bit: request desktop restore / handoff back to `DefaultUser`.
pub const SVC_CTRL_FLAG_RESTORE: u16 = SECURE_DESKTOP_FLAG_RESTORE;
/// Flag bit: request privileged `SendSAS(FALSE)` (`Ctrl+Alt+Del`) injection.
pub const SVC_CTRL_FLAG_SEND_SAS: u16 = SECURE_DESKTOP_FLAG_SEND_SAS;
/// Flag bit: privacy screen must be revoked immediately (`<= 500 ms`).
pub const SVC_CTRL_FLAG_REVOKE_PRIVACY: u16 = 0x0004;
/// Flag bit: capture pipeline handles must be rebuilt on target desktop.
pub const SVC_CTRL_FLAG_REBUILD_CAPTURE: u16 = 0x0008;
/// Flag bit: input injection channel must be rebound on target desktop.
pub const SVC_CTRL_FLAG_REBUILD_INPUT: u16 = 0x0010;

/// Windows Terminal Services (WTS) session notification events monitored in Session 0.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WtsSessionEvent {
    None = 0,
    SessionLogon = 1,
    SessionLogoff = 2,
    SessionLock = 3,
    SessionUnlock = 4,
    ConsoleConnect = 5,
    ConsoleDisconnect = 6,
}

impl WtsSessionEvent {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::SessionLogon),
            2 => Some(Self::SessionLogoff),
            3 => Some(Self::SessionLock),
            4 => Some(Self::SessionUnlock),
            5 => Some(Self::ConsoleConnect),
            6 => Some(Self::ConsoleDisconnect),
            _ => None,
        }
    }
}

/// Observed WinStation input desktop state (`WinSta0\*`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedDesktop {
    Default = 0,
    Winlogon = 1,
    Uac = 2,
    Screensaver = 3,
}

impl ObservedDesktop {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Default),
            1 => Some(Self::Winlogon),
            2 => Some(Self::Uac),
            3 => Some(Self::Screensaver),
            _ => None,
        }
    }

    #[inline]
    pub const fn to_desktop_kind(self) -> DesktopKind {
        match self {
            Self::Default => DesktopKind::DefaultUser,
            Self::Winlogon | Self::Screensaver => DesktopKind::WinlogonLock,
            Self::Uac => DesktopKind::UacSecure,
        }
    }

    /// Returns `true` for `Winlogon`, `Uac`, or `Screensaver` where privacy screen MUST be off.
    #[inline]
    pub const fn requires_privacy_revoke(self) -> bool {
        !matches!(self, Self::Default)
    }
}

/// Fixed 24-byte little-endian binary control message exchanged on `\\.\pipe\zerobound-svc-v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SvcDesktopControlPayload {
    pub desktop_kind: DesktopKind,
    pub net_path_tier: NetPathType,
    pub flags: u16,
    pub console_session_id: u32,
    pub wts_event: WtsSessionEvent,
    pub observed_desktop: ObservedDesktop,
    pub privacy_force_off: bool,
    pub recovery_budget_ms: u32,
    pub event_ts_us: u64,
}

impl SvcDesktopControlPayload {
    /// Encodes into a fixed 24-byte stack buffer with zero heap allocation.
    #[inline]
    pub fn encode_into(&self, out: &mut [u8; SVC_DESKTOP_CTRL_PAYLOAD_BYTES]) {
        out[0] = self.desktop_kind as u8;
        out[1] = self.net_path_tier as u8;
        out[2..4].copy_from_slice(&self.flags.to_le_bytes());
        out[4..8].copy_from_slice(&self.console_session_id.to_le_bytes());
        out[8] = self.wts_event as u8;
        out[9] = self.observed_desktop as u8;
        out[10] = u8::from(self.privacy_force_off);
        out[11] = 0;
        out[12..16].copy_from_slice(&self.recovery_budget_ms.to_le_bytes());
        out[16..24].copy_from_slice(&self.event_ts_us.to_le_bytes());
    }

    /// Decodes from a binary payload slice (`>= 24` bytes) with zero heap allocation.
    pub fn decode_from(src: &[u8]) -> Result<Self, DaemonError> {
        if src.len() < SVC_DESKTOP_CTRL_PAYLOAD_BYTES {
            return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
                expected: SVC_DESKTOP_CTRL_PAYLOAD_BYTES,
                actual: src.len(),
            }));
        }
        let mut r = SliceReader::new(src);
        let raw_kind = r.read_u8()?;
        let desktop_kind = desktop_kind_from_u8(raw_kind)
            .ok_or(DaemonError::Ipc(ProtoError::UnknownChannel(raw_kind)))?;
        let raw_path = r.read_u8()?;
        let net_path_tier = net_path_from_u8(raw_path)
            .ok_or(DaemonError::Ipc(ProtoError::UnknownChannel(raw_path)))?;
        let flags = r.read_u16_le()?;
        let console_session_id = r.read_u32_le()?;
        let raw_wts = r.read_u8()?;
        let wts_event = WtsSessionEvent::from_u8(raw_wts)
            .ok_or(DaemonError::Ipc(ProtoError::UnknownChannel(raw_wts)))?;
        let raw_obs = r.read_u8()?;
        let observed_desktop = ObservedDesktop::from_u8(raw_obs)
            .ok_or(DaemonError::Ipc(ProtoError::UnknownChannel(raw_obs)))?;
        let privacy_force_off = r.read_u8()? != 0;
        let _reserved = r.read_u8()?;
        let recovery_budget_ms = r.read_u32_le()?;
        let event_ts_us = r.read_u64_le()?;

        Ok(Self {
            desktop_kind,
            net_path_tier,
            flags,
            console_session_id,
            wts_event,
            observed_desktop,
            privacy_force_off,
            recovery_budget_ms,
            event_ts_us,
        })
    }
}

/// Encodes a complete 40-byte binary `zb-service <-> zb-agent` IPC frame
/// (`16B ZbIpcHeader(IpcMsgType::SecureDesktopEvt) + 24B SvcDesktopControlPayload`) with zero heap
/// allocations.
pub fn encode_svc_control_frame(
    seq_id: u32,
    payload: &SvcDesktopControlPayload,
    out: &mut [u8; SVC_DESKTOP_CTRL_FRAME_BYTES],
) -> Result<usize, DaemonError> {
    let mut payload_buf = [0u8; SVC_DESKTOP_CTRL_PAYLOAD_BYTES];
    payload.encode_into(&mut payload_buf);
    let header = ZbIpcHeader::new(
        IpcMsgType::SecureDesktopEvt,
        seq_id,
        SVC_DESKTOP_CTRL_PAYLOAD_BYTES as u32,
        0,
    );
    Ok(write_ipc_frame(&header, &payload_buf, out)?)
}

/// Decodes and validates a 16B `ZbIpcHeader` + 24B [`SvcDesktopControlPayload`] binary IPC frame
/// with zero heap allocations.
pub fn decode_svc_control_frame(
    frame: &[u8],
) -> Result<(ZbIpcHeader, SvcDesktopControlPayload), DaemonError> {
    let (header, payload_slice, _rest) = parse_ipc_frame(frame)?;
    if header.msg_type != IpcMsgType::SecureDesktopEvt as u16 {
        return Err(DaemonError::Ipc(ProtoError::UnknownChannel(
            (header.msg_type & 0xFF) as u8,
        )));
    }
    let payload = SvcDesktopControlPayload::decode_from(payload_slice)?;
    Ok((header, payload))
}

/// Bounded recovery action emitted by [`Session0DesktopSupervisor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Immediately revoke privacy screen within `PRIVACY_FORCE_RESTORE_MAX_MS` (`<= 500 ms`).
    RevokePrivacyScreen { max_restore_ms: u64 },
    /// Rebind worker thread desktop via `OpenInputDesktop` + `SetThreadDesktop`.
    RebindInputDesktop {
        target: DesktopKind,
        session_id: u32,
    },
    /// Rebuild GPU/DXGI/GDI capture pipeline handles on `target`.
    RebuildCapturePipeline {
        target: DesktopKind,
        session_id: u32,
    },
    /// Rebuild `SendInput` / input injection channel on `target`.
    RebuildInputChannel {
        target: DesktopKind,
        session_id: u32,
    },
    /// Transmit 16B-framed binary control message over `\\.\pipe\zerobound-svc-v1`.
    NotifySvcIpc {
        seq_id: u32,
        payload: SvcDesktopControlPayload,
    },
    /// Invoke Session 0 privileged `SendSAS(FALSE)` (`Ctrl+Alt+Del`).
    InvokeSendSas { session_id: u32 },
}

/// Stack-allocated bounded action plan produced for a Session 0 desktop or WTS transition.
#[derive(Debug, Clone, Copy)]
pub struct DesktopRecoveryPlan {
    actions: [Option<RecoveryAction>; MAX_RECOVERY_PLAN_ACTIONS],
    action_len: usize,
    pub target_desktop: ObservedDesktop,
    pub console_session_id: u32,
    pub privacy_revoked: bool,
    pub ipc_seq_id: u32,
    ipc_frame: [u8; SVC_DESKTOP_CTRL_FRAME_BYTES],
    ipc_frame_len: usize,
}

impl DesktopRecoveryPlan {
    fn new(target_desktop: ObservedDesktop, console_session_id: u32, ipc_seq_id: u32) -> Self {
        Self {
            actions: [None; MAX_RECOVERY_PLAN_ACTIONS],
            action_len: 0,
            target_desktop,
            console_session_id,
            privacy_revoked: false,
            ipc_seq_id,
            ipc_frame: [0u8; SVC_DESKTOP_CTRL_FRAME_BYTES],
            ipc_frame_len: 0,
        }
    }

    #[inline]
    fn push(&mut self, action: RecoveryAction) {
        if self.action_len < MAX_RECOVERY_PLAN_ACTIONS {
            self.actions[self.action_len] = Some(action);
            self.action_len += 1;
        }
    }

    #[inline]
    pub const fn action_count(&self) -> usize {
        self.action_len
    }

    #[inline]
    pub fn action(&self, index: usize) -> Option<RecoveryAction> {
        if index < self.action_len {
            self.actions[index]
        } else {
            None
        }
    }

    #[inline]
    pub fn actions(&self) -> impl Iterator<Item = RecoveryAction> + '_ {
        self.actions[..self.action_len].iter().flatten().copied()
    }

    #[inline]
    pub fn ipc_frame_bytes(&self) -> &[u8] {
        &self.ipc_frame[..self.ipc_frame_len]
    }
}

/// Metrics emitted when [`Session0DesktopSupervisor::complete_recovery`] finishes a desktop switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryCompletion {
    pub desktop: ObservedDesktop,
    pub elapsed_us: u64,
    pub within_sla: bool,
}

/// Zero-heap-allocation Session 0 desktop & UAC penetration supervisor for `zb-service`.
#[derive(Debug, Clone)]
pub struct Session0DesktopSupervisor {
    active_console_session_id: u32,
    current_desktop: ObservedDesktop,
    active_net_path: NetPathType,
    next_ipc_seq: u32,
    in_flight_start_us: Option<u64>,
    last_recovery_latency_us: u64,
    max_recovery_latency_us: u64,
    transitions_total: u64,
    recoveries_completed: u64,
    sla_violations: u64,
    privacy_revocations: u64,
    sas_requests: u64,
}

impl Default for Session0DesktopSupervisor {
    fn default() -> Self {
        Self::new(1)
    }
}

impl Session0DesktopSupervisor {
    /// Creates a Session 0 supervisor bound to `initial_console_session_id` (typically Session 1).
    #[inline]
    pub const fn new(initial_console_session_id: u32) -> Self {
        Self {
            active_console_session_id: initial_console_session_id,
            current_desktop: ObservedDesktop::Default,
            active_net_path: NetPathType::LanDirect,
            next_ipc_seq: 1,
            in_flight_start_us: None,
            last_recovery_latency_us: 0,
            max_recovery_latency_us: 0,
            transitions_total: 0,
            recoveries_completed: 0,
            sla_violations: 0,
            privacy_revocations: 0,
            sas_requests: 0,
        }
    }

    /// Canonical Windows Session 0 service IPC pipe (`\\.\pipe\zerobound-svc-v1`).
    #[inline]
    pub const fn svc_pipe_name(&self) -> &'static str {
        WIN_SVC_PIPE_NAME
    }

    #[inline]
    pub const fn active_console_session_id(&self) -> u32 {
        self.active_console_session_id
    }

    #[inline]
    pub const fn current_desktop(&self) -> ObservedDesktop {
        self.current_desktop
    }

    #[inline]
    pub const fn active_net_path(&self) -> NetPathType {
        self.active_net_path
    }

    #[inline]
    pub fn set_net_path(&mut self, path: NetPathType) {
        self.active_net_path = path;
    }

    #[inline]
    pub const fn last_recovery_latency_us(&self) -> u64 {
        self.last_recovery_latency_us
    }

    #[inline]
    pub const fn max_recovery_latency_us(&self) -> u64 {
        self.max_recovery_latency_us
    }

    #[inline]
    pub const fn transitions_total(&self) -> u64 {
        self.transitions_total
    }

    #[inline]
    pub const fn recoveries_completed(&self) -> u64 {
        self.recoveries_completed
    }

    #[inline]
    pub const fn sla_violations(&self) -> u64 {
        self.sla_violations
    }

    #[inline]
    pub const fn privacy_revocations(&self) -> u64 {
        self.privacy_revocations
    }

    #[inline]
    pub const fn sas_requests(&self) -> u64 {
        self.sas_requests
    }

    #[inline]
    fn allocate_seq_id(&mut self) -> u32 {
        let seq = self.next_ipc_seq;
        self.next_ipc_seq = self.next_ipc_seq.wrapping_add(1);
        if self.next_ipc_seq == 0 {
            self.next_ipc_seq = 1;
        }
        seq
    }

    /// Handles an observed input desktop switch (`Default <-> Winlogon / UAC / Screensaver`).
    ///
    /// Produces a bounded zero-allocation [`DesktopRecoveryPlan`] containing:
    /// 1. Mandatory immediate privacy screen revocation (`<= 500 ms`) whenever leaving `Default`;
    /// 2. `OpenInputDesktop` / `SetThreadDesktop` desktop rebind;
    /// 3. Capture pipeline & input channel rebuild actions;
    /// 4. Pre-encoded 40-byte binary `ZbIpcHeader` + `SvcDesktopControlPayload` control frame for
    ///    `\\.\pipe\zerobound-svc-v1`.
    pub fn on_desktop_switch(
        &mut self,
        next: ObservedDesktop,
        now_us: u64,
        bridge: Option<&HostDesktopBridge>,
        privacy_watchdog: Option<&PrivacyScreenWatchdog>,
    ) -> Result<DesktopRecoveryPlan, DaemonError> {
        self.handle_transition_internal(
            next,
            WtsSessionEvent::None,
            self.active_console_session_id,
            false,
            now_us,
            bridge,
            privacy_watchdog,
        )
    }

    /// Handles a Windows Terminal Services notification (`WTS_SESSION_LOGON`, `LOGOFF`, `LOCK`,
    /// `UNLOCK`, `CONSOLE_CONNECT`, `CONSOLE_DISCONNECT`) in Session 0.
    pub fn on_wts_event(
        &mut self,
        event: WtsSessionEvent,
        session_id: u32,
        now_us: u64,
        bridge: Option<&HostDesktopBridge>,
        privacy_watchdog: Option<&PrivacyScreenWatchdog>,
    ) -> Result<DesktopRecoveryPlan, DaemonError> {
        if matches!(
            event,
            WtsSessionEvent::SessionLogon
                | WtsSessionEvent::SessionUnlock
                | WtsSessionEvent::ConsoleConnect
        ) {
            self.active_console_session_id = session_id;
        }

        let target = match event {
            WtsSessionEvent::SessionLock
            | WtsSessionEvent::SessionLogoff
            | WtsSessionEvent::ConsoleDisconnect => ObservedDesktop::Winlogon,
            WtsSessionEvent::SessionLogon
            | WtsSessionEvent::SessionUnlock
            | WtsSessionEvent::ConsoleConnect => ObservedDesktop::Default,
            WtsSessionEvent::None => self.current_desktop,
        };

        self.handle_transition_internal(
            target,
            event,
            self.active_console_session_id,
            false,
            now_us,
            bridge,
            privacy_watchdog,
        )
    }

    /// Handles a remote or local `Ctrl+Alt+Del` (SAS) request.
    ///
    /// Mandatorily revokes any active privacy screen immediately (`<= 500 ms` safety ceiling),
    /// emits `InvokeSendSas`, switches desktop state to `Winlogon`, and builds the binary IPC
    /// control frame carrying `SVC_CTRL_FLAG_SEND_SAS`.
    pub fn on_sas_request(
        &mut self,
        now_us: u64,
        bridge: Option<&HostDesktopBridge>,
        privacy_watchdog: Option<&PrivacyScreenWatchdog>,
    ) -> Result<DesktopRecoveryPlan, DaemonError> {
        self.sas_requests = self.sas_requests.saturating_add(1);
        self.handle_transition_internal(
            ObservedDesktop::Winlogon,
            WtsSessionEvent::None,
            self.active_console_session_id,
            true,
            now_us,
            bridge,
            privacy_watchdog,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_transition_internal(
        &mut self,
        next: ObservedDesktop,
        wts_event: WtsSessionEvent,
        session_id: u32,
        send_sas: bool,
        now_us: u64,
        bridge: Option<&HostDesktopBridge>,
        privacy_watchdog: Option<&PrivacyScreenWatchdog>,
    ) -> Result<DesktopRecoveryPlan, DaemonError> {
        let prev = self.current_desktop;
        self.current_desktop = next;
        self.transitions_total = self.transitions_total.saturating_add(1);
        self.in_flight_start_us = Some(now_us);

        let seq_id = self.allocate_seq_id();
        let mut plan = DesktopRecoveryPlan::new(next, session_id, seq_id);

        let force_privacy_off = next.requires_privacy_revoke() || send_sas;
        if force_privacy_off {
            plan.push(RecoveryAction::RevokePrivacyScreen {
                max_restore_ms: PRIVACY_FORCE_RESTORE_MAX_MS,
            });
            if let Some(wd) = privacy_watchdog {
                if wd.is_privacy_active() {
                    let reason = if send_sas {
                        PrivacyRestoreReason::EmergencyCtrlAltDel
                    } else {
                        PrivacyRestoreReason::SecureDesktopSwitch
                    };
                    let _ = wd.force_restore(reason);
                    plan.privacy_revoked = true;
                    self.privacy_revocations = self.privacy_revocations.saturating_add(1);
                }
            }
        }

        let target_kind = next.to_desktop_kind();
        if let Some(b) = bridge {
            let _ = b.on_secure_desktop_event(target_kind);
        }

        if send_sas {
            plan.push(RecoveryAction::InvokeSendSas { session_id });
        }

        // Rebind input desktop + rebuild capture & input channels for seamless UAC/lock handoff.
        plan.push(RecoveryAction::RebindInputDesktop {
            target: target_kind,
            session_id,
        });
        plan.push(RecoveryAction::RebuildCapturePipeline {
            target: target_kind,
            session_id,
        });
        plan.push(RecoveryAction::RebuildInputChannel {
            target: target_kind,
            session_id,
        });

        let mut flags = SVC_CTRL_FLAG_REBUILD_CAPTURE | SVC_CTRL_FLAG_REBUILD_INPUT;
        if force_privacy_off {
            flags |= SVC_CTRL_FLAG_REVOKE_PRIVACY;
        }
        if send_sas {
            flags |= SVC_CTRL_FLAG_SEND_SAS;
        }
        if matches!(next, ObservedDesktop::Default) && prev != ObservedDesktop::Default {
            flags |= SVC_CTRL_FLAG_RESTORE;
        }

        let payload = SvcDesktopControlPayload {
            desktop_kind: target_kind,
            net_path_tier: self.active_net_path,
            flags,
            console_session_id: session_id,
            wts_event,
            observed_desktop: next,
            privacy_force_off: force_privacy_off,
            recovery_budget_ms: SESSION0_RECOVERY_SLA_MS as u32,
            event_ts_us: now_us,
        };

        plan.ipc_frame_len = encode_svc_control_frame(seq_id, &payload, &mut plan.ipc_frame)?;
        plan.push(RecoveryAction::NotifySvcIpc { seq_id, payload });

        Ok(plan)
    }

    /// Marks the active desktop switch recovery completed at `now_us` and evaluates the
    /// `<= 150 ms` (`150_000 us`) recovery latency gate.
    pub fn complete_recovery(
        &mut self,
        now_us: u64,
        bridge: Option<&HostDesktopBridge>,
    ) -> RecoveryCompletion {
        let elapsed_us = self
            .in_flight_start_us
            .take()
            .map_or(0, |start| now_us.saturating_sub(start));
        let within_sla = elapsed_us <= SESSION0_RECOVERY_SLA_US;

        self.last_recovery_latency_us = elapsed_us;
        if elapsed_us > self.max_recovery_latency_us {
            self.max_recovery_latency_us = elapsed_us;
        }
        self.recoveries_completed = self.recoveries_completed.saturating_add(1);
        if !within_sla {
            self.sla_violations = self.sla_violations.saturating_add(1);
        }

        if matches!(self.current_desktop, ObservedDesktop::Default) {
            if let Some(b) = bridge {
                let _ = b.switch_and_restore(self.active_net_path);
            }
        }

        RecoveryCompletion {
            desktop: self.current_desktop,
            elapsed_us,
            within_sla,
        }
    }

    /// Rebinds the calling thread to the active WinStation input desktop via Win32
    /// `OpenInputDesktop` + `SetThreadDesktop`.
    ///
    /// On non-Windows hosts returns `Err(DaemonError::UnsupportedPlatform)`.
    pub fn rebind_current_thread_to_input_desktop() -> Result<(), DaemonError> {
        #[cfg(target_os = "windows")]
        {
            win_desktop::rebind_to_input_desktop()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(DaemonError::UnsupportedPlatform)
        }
    }
}

#[cfg(target_os = "windows")]
mod win_desktop {
    use crate::contract::DaemonError;
    use std::cell::RefCell;
    use std::ffi::c_void;

    type HDesk = *mut c_void;
    const GENERIC_ALL: u32 = 0x1000_0000;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> HDesk;
        fn SetThreadDesktop(h_desktop: HDesk) -> i32;
        fn CloseDesktop(h_desktop: HDesk) -> i32;
    }

    /// RAII guard for a thread-owned `HDESK` obtained via `OpenInputDesktop`.
    /// Never holds or closes the process's initial default desktop handle.
    struct OwnedThreadDesktop(HDesk);

    impl Drop for OwnedThreadDesktop {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was obtained from `OpenInputDesktop`, owned exclusively by this
                // thread-local guard, and has not been closed previously.
                unsafe {
                    let _ = CloseDesktop(self.0);
                }
                self.0 = std::ptr::null_mut();
            }
        }
    }

    thread_local! {
        static OWNED_INPUT_DESKTOP: RefCell<OwnedThreadDesktop> =
            const { RefCell::new(OwnedThreadDesktop(std::ptr::null_mut())) };
    }

    pub fn rebind_to_input_desktop() -> Result<(), DaemonError> {
        // SAFETY: `OpenInputDesktop` takes only scalar flags and returns a new owned `HDESK`
        // handle or NULL on error.
        let new_hdesk = unsafe { OpenInputDesktop(0, 0, GENERIC_ALL) };
        if new_hdesk.is_null() {
            return Err(DaemonError::PrivilegeError(
                "OpenInputDesktop failed on Session 0 desktop rebind".into(),
            ));
        }

        // SAFETY: `new_hdesk` is a valid non-null `HDESK` obtained from `OpenInputDesktop`.
        let ok = unsafe { SetThreadDesktop(new_hdesk) };
        if ok == 0 {
            // `SetThreadDesktop` failed, so `new_hdesk` is NOT attached to this thread and must be
            // closed immediately to avoid leaking a kernel handle.
            // SAFETY: `new_hdesk` is owned by this call and not bound to any thread.
            unsafe {
                let _ = CloseDesktop(new_hdesk);
            }
            return Err(DaemonError::PrivilegeError(
                "SetThreadDesktop failed during secure desktop recovery".into(),
            ));
        }

        // `SetThreadDesktop(new_hdesk)` succeeded: store `new_hdesk` as the thread's active owned
        // handle and close ONLY the previously owned `HDESK` (which is no longer active on this
        // thread, avoiding `ERROR_BUSY` and never closing the process's initial default desktop).
        OWNED_INPUT_DESKTOP.with(|cell| {
            let mut guard = cell.borrow_mut();
            let prev = std::mem::replace(&mut guard.0, new_hdesk);
            if !prev.is_null() && prev != new_hdesk {
                // SAFETY: `prev` was previously returned by `OpenInputDesktop`, is no longer the
                // calling thread's active desktop after `SetThreadDesktop(new_hdesk)`, and is
                // closed exactly once here.
                unsafe {
                    let _ = CloseDesktop(prev);
                }
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::PrivacyWatchdogConfig;

    #[test]
    fn uac_switch_revokes_privacy_builds_ipc_frame_and_tracks_150ms_sla() {
        let mut sup = Session0DesktopSupervisor::new(1);
        let bridge = HostDesktopBridge::new();
        let wd = PrivacyScreenWatchdog::new(PrivacyWatchdogConfig::default());
        wd.activate(1_000);
        assert!(wd.is_privacy_active());

        // Default -> UAC Secure Desktop at t = 1_000_000 us
        let plan = sup
            .on_desktop_switch(ObservedDesktop::Uac, 1_000_000, Some(&bridge), Some(&wd))
            .unwrap();
        assert!(plan.privacy_revoked);
        assert!(!wd.is_privacy_active());
        assert_eq!(bridge.active_desktop().unwrap(), DesktopKind::UacSecure);
        assert!(plan.actions().any(|a| matches!(
            a,
            RecoveryAction::RevokePrivacyScreen {
                max_restore_ms: PRIVACY_FORCE_RESTORE_MAX_MS
            }
        )));
        assert!(plan.actions().any(|a| matches!(
            a,
            RecoveryAction::RebindInputDesktop {
                target: DesktopKind::UacSecure,
                ..
            }
        )));

        // Verify 16B ZbIpcHeader + 24B binary payload roundtrip
        assert_eq!(plan.ipc_frame_bytes().len(), SVC_DESKTOP_CTRL_FRAME_BYTES);
        let (hdr, decoded) = decode_svc_control_frame(plan.ipc_frame_bytes()).unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::SecureDesktopEvt as u16);
        assert_eq!(decoded.desktop_kind, DesktopKind::UacSecure);
        assert!(decoded.privacy_force_off);

        // Recovery completes in 42 ms (<= 150 ms SLA)
        let done = sup.complete_recovery(1_042_000, Some(&bridge));
        assert!(done.within_sla);
        assert_eq!(done.elapsed_us, 42_000);
        assert_eq!(sup.sla_violations(), 0);

        // Return UAC -> Default in 38 ms
        let back = sup
            .on_desktop_switch(ObservedDesktop::Default, 2_000_000, Some(&bridge), Some(&wd))
            .unwrap();
        let (_, back_payload) = decode_svc_control_frame(back.ipc_frame_bytes()).unwrap();
        assert_eq!(back_payload.desktop_kind, DesktopKind::DefaultUser);
        assert_ne!(back_payload.flags & SVC_CTRL_FLAG_RESTORE, 0);
        let back_done = sup.complete_recovery(2_038_000, Some(&bridge));
        assert!(back_done.within_sla);
        assert_eq!(bridge.active_desktop().unwrap(), DesktopKind::DefaultUser);
    }

    #[test]
    fn sas_and_screensaver_force_privacy_revoke_and_emit_send_sas() {
        let mut sup = Session0DesktopSupervisor::new(2);
        let wd = PrivacyScreenWatchdog::new(PrivacyWatchdogConfig::default());
        wd.activate(5_000);

        let sas_plan = sup.on_sas_request(5_000_000, None, Some(&wd)).unwrap();
        assert!(sas_plan.privacy_revoked);
        assert!(!wd.is_privacy_active());
        assert!(sas_plan
            .actions()
            .any(|a| matches!(a, RecoveryAction::InvokeSendSas { session_id: 2 })));
        let (_, payload) = decode_svc_control_frame(sas_plan.ipc_frame_bytes()).unwrap();
        assert_ne!(payload.flags & SVC_CTRL_FLAG_SEND_SAS, 0);

        wd.activate(6_000);
        let ss_plan = sup
            .on_desktop_switch(ObservedDesktop::Screensaver, 6_000_000, None, Some(&wd))
            .unwrap();
        assert!(ss_plan.privacy_revoked);
        assert!(!wd.is_privacy_active());
    }
}
