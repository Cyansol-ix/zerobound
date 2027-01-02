//! Single-thread standby event loop (`current_thread` Tokio), lazy 6.0 MiB `ArenaSlabPool`
//! allocation/reclamation, zero-allocation 45s signaling heartbeat ticks, and `PrivacyScreenWatchdog`.

use crate::contract::{
    DaemonError, DaemonRole, DesktopKind, PrivacyWatchdogConfig,
};
use crate::imp::desktop_bridge::HostDesktopBridge;
use crate::imp::ipc_server::LocalIpcServer;
use crate::imp::wol::{WolBurstReport, WolError, WolTargetEntry, WolTargetRegistry};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zb_input::{
    FreezeFlushSummary, FreezeSubmitOutcome, FreezeTickOutcome, InputError, InputEvent,
    InputInjector, InputWatchdog, InputWatchdogPolicy, MigrationInputFreezeBuffer,
};
use zb_net::{
    DscpClass, NetworkPathEvent, STANDBY_HEARTBEAT_FRAME_BYTES, SinglePortMux,
    StandbyHeartbeatFrame, StandbySignalClient,
};
use zb_proto::{
    ArenaSlabPool, DEFAULT_MEDIA_UDP_PORT, DeviceId, MAX_MEDIA_UDP_PORT, PathState, PrivacyMode,
    PrivacyRestoreCode, PrivacyScreensaverStyle, ProtoError, SIGNAL_HEARTBEAT_INTERVAL_SEC,
};

/// Delay after returning to standby before dropping and returning the 6.0 MiB `ArenaSlabPool`
/// back to the operating system (`AGENTS.md` §1.3: 5 seconds).
pub const SESSION_RECLAIM_DELAY_MS: u64 = 5_000;

/// Coalesced standby maintenance interval (`1000 ms` -> `<= 1 wakeup/s`, well below `< 3 wakeups/s`).
pub const STANDBY_MAINTENANCE_INTERVAL_MS: u64 = 1_000;

/// Reason a privacy screen restoration was forced or completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyRestoreReason {
    NormalSessionEnd,
    HeartbeatTimeout,
    EmergencyCtrlAltDel,
    EmergencyHotkey,
    AgentCrashDetected,
    SecureDesktopSwitch,
}

impl PrivacyRestoreReason {
    /// Maps the daemon restore reason to the compact wire [`PrivacyRestoreCode`].
    #[inline]
    pub const fn to_wire_code(self) -> PrivacyRestoreCode {
        match self {
            Self::NormalSessionEnd => PrivacyRestoreCode::SessionDisconnect,
            Self::HeartbeatTimeout => PrivacyRestoreCode::HeartbeatTimeout,
            Self::EmergencyCtrlAltDel => PrivacyRestoreCode::EmergencyCtrlAltDel,
            Self::EmergencyHotkey => PrivacyRestoreCode::EmergencyHotkey,
            Self::AgentCrashDetected => PrivacyRestoreCode::SessionDisconnect,
            Self::SecureDesktopSwitch => PrivacyRestoreCode::SecureDesktopSwitch,
        }
    }
}

/// Callback invoked synchronously when `PrivacyScreenWatchdog` forces physical display restoration.
pub type PrivacyRestoreCallback = Arc<dyn Fn(PrivacyRestoreReason) + Send + Sync>;

#[inline]
pub fn monotonic_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Hardware-safety watchdog enforcing the `5000 ms` heartbeat timeout and `3x Ctrl+Alt+Del` /
/// emergency local hotkey escape hatch for physical privacy mode (`<= 500 ms` force-restore SLA).
pub struct PrivacyScreenWatchdog {
    config: PrivacyWatchdogConfig,
    privacy_active: AtomicBool,
    active_mode: AtomicU8,
    active_style: AtomicU8,
    last_heartbeat_ms: AtomicU64,
    cad_press_count: AtomicU8,
    cad_first_press_ms: AtomicU64,
    restore_count: AtomicU64,
    last_restore_latency_us: AtomicU64,
    last_restore_reason: RwLock<Option<PrivacyRestoreReason>>,
    restore_callback: RwLock<Option<PrivacyRestoreCallback>>,
}

impl Default for PrivacyScreenWatchdog {
    fn default() -> Self {
        Self::new(PrivacyWatchdogConfig::default())
    }
}

impl PrivacyScreenWatchdog {
    /// Creates a watchdog with the given timeout and CAD escape thresholds.
    pub fn new(config: PrivacyWatchdogConfig) -> Self {
        Self {
            config,
            privacy_active: AtomicBool::new(false),
            active_mode: AtomicU8::new(PrivacyMode::Off as u8),
            active_style: AtomicU8::new(PrivacyScreensaverStyle::ObsidianShield as u8),
            last_heartbeat_ms: AtomicU64::new(0),
            cad_press_count: AtomicU8::new(0),
            cad_first_press_ms: AtomicU64::new(0),
            restore_count: AtomicU64::new(0),
            last_restore_latency_us: AtomicU64::new(0),
            last_restore_reason: RwLock::new(None),
            restore_callback: RwLock::new(None),
        }
    }

    /// Creates a watchdog with a physical-display restore callback pre-installed.
    pub fn with_restore_callback<F>(config: PrivacyWatchdogConfig, cb: F) -> Self
    where
        F: Fn(PrivacyRestoreReason) + Send + Sync + 'static,
    {
        let wd = Self::new(config);
        wd.set_restore_callback(Arc::new(cb));
        wd
    }

    /// Replaces the physical-display restore callback.
    pub fn set_restore_callback(&self, cb: PrivacyRestoreCallback) {
        if let Ok(mut guard) = self.restore_callback.write() {
            *guard = Some(cb);
        }
    }

    /// Returns the active [`PrivacyWatchdogConfig`].
    #[inline]
    pub const fn config(&self) -> PrivacyWatchdogConfig {
        self.config
    }

    /// Activates privacy screen mode (`DisplayOff`) and arms the `heartbeat_timeout_ms` watchdog.
    pub fn activate(&self, now_ms: u64) {
        self.activate_mode(
            PrivacyMode::DisplayOff,
            PrivacyScreensaverStyle::ObsidianShield,
            now_ms,
        );
    }

    /// Activates a specific [`PrivacyMode`] + [`PrivacyScreensaverStyle`] and arms the 5s watchdog.
    /// Passing `PrivacyMode::Off` cleanly deactivates privacy mode.
    pub fn activate_mode(
        &self,
        mode: PrivacyMode,
        style: PrivacyScreensaverStyle,
        now_ms: u64,
    ) {
        if !mode.is_active() {
            self.deactivate();
            return;
        }
        self.active_mode.store(mode as u8, Ordering::Release);
        self.active_style.store(style as u8, Ordering::Release);
        self.last_heartbeat_ms.store(now_ms, Ordering::Release);
        self.cad_press_count.store(0, Ordering::Release);
        self.cad_first_press_ms.store(0, Ordering::Release);
        self.privacy_active.store(true, Ordering::Release);
    }

    /// Cleanly deactivates privacy screen mode without recording an emergency fault.
    pub fn deactivate(&self) {
        self.privacy_active.store(false, Ordering::Release);
        self.active_mode
            .store(PrivacyMode::Off as u8, Ordering::Release);
        self.cad_press_count.store(0, Ordering::Release);
        self.cad_first_press_ms.store(0, Ordering::Release);
    }

    /// Returns the active [`PrivacyMode`] (`Off` / `DisplayOff` / `Screensaver`).
    #[inline]
    pub fn active_mode(&self) -> PrivacyMode {
        if !self.is_privacy_active() {
            return PrivacyMode::Off;
        }
        PrivacyMode::from_u8(self.active_mode.load(Ordering::Acquire))
            .unwrap_or(PrivacyMode::Off)
    }

    /// Returns the active [`PrivacyScreensaverStyle`].
    #[inline]
    pub fn active_style(&self) -> PrivacyScreensaverStyle {
        PrivacyScreensaverStyle::from_u8(self.active_style.load(Ordering::Acquire))
            .unwrap_or(PrivacyScreensaverStyle::ObsidianShield)
    }

    /// Returns `true` while physical displays are blanked or covered in privacy mode.
    #[inline]
    pub fn is_privacy_active(&self) -> bool {
        self.privacy_active.load(Ordering::Acquire)
    }

    /// Feeds a valid remote session heartbeat timestamp to prevent watchdog timeout.
    pub fn on_heartbeat(&self, now_ms: u64) {
        if self.is_privacy_active() {
            self.last_heartbeat_ms.store(now_ms, Ordering::Release);
        }
    }

    /// Immediately exits privacy mode upon receiving the local emergency escape hotkey
    /// (`Ctrl+Shift+Alt+Esc` / `Ctrl+Alt+P` on Windows; `Cmd+Opt+Ctrl+Esc` / `Ctrl+Opt+P` on macOS).
    pub fn on_emergency_hotkey(&self) -> bool {
        if !self.is_privacy_active() {
            return false;
        }
        self.force_restore(PrivacyRestoreReason::EmergencyHotkey);
        true
    }

    /// Records a local physical `Ctrl+Alt+Del` press. Once `cad_emergency_exit_count` (default 3)
    /// presses occur while privacy screen is active, immediately forces display restore.
    pub fn on_cad_pressed(&self, now_ms: u64) -> bool {
        if !self.is_privacy_active() {
            return false;
        }
        let first_ms = self.cad_first_press_ms.load(Ordering::Acquire);
        // Reset emergency CAD burst counter if presses are separated by > 10 seconds.
        if first_ms == 0 || now_ms.saturating_sub(first_ms) > 10_000 {
            self.cad_first_press_ms.store(now_ms, Ordering::Release);
            self.cad_press_count.store(1, Ordering::Release);
            if self.config.cad_emergency_exit_count <= 1 {
                self.force_restore(PrivacyRestoreReason::EmergencyCtrlAltDel);
                return true;
            }
            return false;
        }
        let count = self.cad_press_count.fetch_add(1, Ordering::AcqRel) + 1;
        if count >= self.config.cad_emergency_exit_count {
            self.force_restore(PrivacyRestoreReason::EmergencyCtrlAltDel);
            return true;
        }
        false
    }

    /// Reacts to a secure desktop switch (`WinlogonLock` / `UacSecure`) by immediately restoring
    /// physical display visibility so the local user retains physical control.
    pub fn on_secure_desktop_transition(&self, desktop: DesktopKind) -> bool {
        if self.is_privacy_active() && desktop != DesktopKind::DefaultUser {
            self.force_restore(PrivacyRestoreReason::SecureDesktopSwitch);
            return true;
        }
        false
    }

    /// Periodic watchdog tick checking whether the `5000 ms` heartbeat deadline expired.
    pub fn tick(&self, now_ms: u64) -> Option<PrivacyRestoreReason> {
        if !self.is_privacy_active() {
            return None;
        }
        let last_hb = self.last_heartbeat_ms.load(Ordering::Acquire);
        if now_ms.saturating_sub(last_hb) >= self.config.heartbeat_timeout_ms {
            self.force_restore(PrivacyRestoreReason::HeartbeatTimeout);
            return Some(PrivacyRestoreReason::HeartbeatTimeout);
        }
        None
    }

    /// Immediately forces privacy screen exit, resets state, and invokes the restore callback.
    /// Measures execution latency against `force_restore_max_ms` (`<= 500 ms`).
    pub fn force_restore(&self, reason: PrivacyRestoreReason) -> Duration {
        let start = Instant::now();
        let was_active = self.privacy_active.swap(false, Ordering::AcqRel);
        self.active_mode
            .store(PrivacyMode::Off as u8, Ordering::Release);
        self.cad_press_count.store(0, Ordering::Release);
        self.cad_first_press_ms.store(0, Ordering::Release);

        if was_active {
            self.restore_count.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut guard) = self.last_restore_reason.write() {
                *guard = Some(reason);
            }
            let cb = self
                .restore_callback
                .read()
                .ok()
                .and_then(|guard| guard.clone());
            if let Some(callback) = cb {
                callback(reason);
            }
        }

        let elapsed = start.elapsed();
        self.last_restore_latency_us
            .store(elapsed.as_micros() as u64, Ordering::Release);
        elapsed
    }

    /// Total number of forced restorations executed.
    #[inline]
    pub fn restore_count(&self) -> u64 {
        self.restore_count.load(Ordering::Relaxed)
    }

    /// Most recent forced restoration reason.
    pub fn last_restore_reason(&self) -> Option<PrivacyRestoreReason> {
        self.last_restore_reason.read().ok().and_then(|g| *g)
    }

    /// Latency in microseconds of the most recent `force_restore` call.
    #[inline]
    pub fn last_restore_latency_us(&self) -> u64 {
        self.last_restore_latency_us.load(Ordering::Acquire)
    }
}

// ============================================================================
// Lazy 6.0 MiB ArenaSlabPool Lifecycle & Standby Daemon Controller
// ============================================================================

struct LazySessionResources {
    active_sessions: u32,
    slab_pool: Option<ArenaSlabPool>,
    standby_entered_at_ms: Option<u64>,
    reclaim_delay_ms: u64,
    total_allocations: u64,
    total_reclaims: u64,
}

impl LazySessionResources {
    fn new(reclaim_delay_ms: u64) -> Self {
        Self {
            active_sessions: 0,
            slab_pool: None,
            standby_entered_at_ms: None,
            reclaim_delay_ms,
            total_allocations: 0,
            total_reclaims: 0,
        }
    }
}

/// Builds the minimal single-threaded Tokio `current_thread` runtime mandated for standby mode
/// (`AGENTS.md` §1.3: `1~2` threads, `<= 15 MB` RAM, `< 3 wakeups/s`).
pub fn build_standby_runtime() -> Result<tokio::runtime::Runtime, DaemonError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(DaemonError::Io)
}

/// Coordinates `InputWatchdog` (`300 ms` Active) and `MigrationInputFreezeBuffer` (`600 ms`
/// 0-RTT migration hold) with zero dynamic heap allocation inside `zb-daemon`.
#[derive(Debug, Clone)]
pub struct HostMigrationInputGuard {
    watchdog: InputWatchdog,
    freeze_buffer: MigrationInputFreezeBuffer,
    migrating_session_id: Option<u32>,
}

impl Default for HostMigrationInputGuard {
    fn default() -> Self {
        Self::new(0)
    }
}

impl HostMigrationInputGuard {
    #[inline]
    pub const fn new(now_ms: u64) -> Self {
        Self {
            watchdog: InputWatchdog::new(
                InputWatchdogPolicy {
                    active_timeout_ms: zb_input::STUCK_KEY_TIMEOUT_MS,
                    migration_hold_ms: zb_input::MIGRATION_HOLD_MS,
                    path_state: PathState::Active,
                },
                now_ms,
            ),
            freeze_buffer: MigrationInputFreezeBuffer::new(),
            migrating_session_id: None,
        }
    }

    #[inline]
    pub const fn is_frozen(&self) -> bool {
        self.freeze_buffer.is_frozen()
    }

    #[inline]
    pub const fn migrating_session_id(&self) -> Option<u32> {
        self.migrating_session_id
    }

    #[inline]
    pub const fn watchdog(&self) -> &InputWatchdog {
        &self.watchdog
    }

    #[inline]
    pub const fn freeze_buffer(&self) -> &MigrationInputFreezeBuffer {
        &self.freeze_buffer
    }

    /// Enters the `600 ms` 0-RTT migration input protection window for `session_id`.
    #[inline]
    pub fn on_migration_start(&mut self, session_id: u32, path_state: PathState, now_ms: u64) {
        self.migrating_session_id = Some(session_id);
        self.freeze_buffer
            .begin_freeze_with_watchdog(&mut self.watchdog, path_state, now_ms);
    }

    /// Submits an incoming [`InputEvent`] through the freeze buffer & anti-stuck-key watchdog.
    #[inline]
    pub fn submit_input(
        &mut self,
        event: InputEvent,
        now_ms: u64,
        injector: &dyn InputInjector,
    ) -> Result<FreezeSubmitOutcome, InputError> {
        let outcome = self
            .freeze_buffer
            .submit(event, now_ms, &mut self.watchdog, injector)?;
        if matches!(outcome, FreezeSubmitOutcome::TimedOutReleased { .. }) {
            self.migrating_session_id = None;
        }
        Ok(outcome)
    }

    /// Completes 0-RTT migration, flushing FIFO discrete keys, coalesced relative mouse deltas,
    /// and the latest deduplicated absolute cursor position (or releasing all keys if `>= 600 ms`).
    #[inline]
    pub fn on_migration_complete(
        &mut self,
        now_ms: u64,
        injector: &dyn InputInjector,
    ) -> Result<FreezeFlushSummary, InputError> {
        let summary =
            self.freeze_buffer
                .on_migration_complete(now_ms, &mut self.watchdog, injector)?;
        self.migrating_session_id = None;
        Ok(summary)
    }

    /// Reacts to a transport [`NetworkPathEvent`], completing an active 0-RTT migration freeze
    /// only when the event matches `migrating_session_id` (preventing cross-session interference).
    #[inline]
    pub fn on_network_path_event(
        &mut self,
        event: &NetworkPathEvent,
        now_ms: u64,
        injector: &dyn InputInjector,
    ) -> Result<Option<FreezeFlushSummary>, InputError> {
        if event.is_zero_rtt_migration
            && self.freeze_buffer.is_frozen()
            && self
                .migrating_session_id
                .is_none_or(|id| id == event.session_id)
        {
            let summary = self.on_migration_complete(now_ms, injector)?;
            return Ok(Some(summary));
        }
        Ok(None)
    }

    /// Evaluates either the `600 ms` migration freeze deadline or the `300 ms` active watchdog.
    #[inline]
    pub fn tick(&mut self, now_ms: u64, injector: &dyn InputInjector) -> FreezeTickOutcome {
        let outcome = self.freeze_buffer.tick(now_ms, &mut self.watchdog, injector);
        if matches!(outcome, FreezeTickOutcome::TimeoutReleased { .. }) {
            self.migrating_session_id = None;
        }
        outcome
    }
}

/// Pure-native standby daemon controller multiplexing:
/// 1. Local 16B binary IPC server (`LocalIpcServer`)
/// 2. Zero-allocation `45s` coalesced standby signaling heartbeat (`StandbySignalClient` + 8 KiB ring)
/// 3. Single-port UDP `47990` wake listener (`SinglePortMux`)
/// 4. Lazy 6.0 MiB `ArenaSlabPool` allocation on session start & OS reclamation 5s after standby
/// 5. `PrivacyScreenWatchdog` hardware safety sentinel
/// 6. `HostMigrationInputGuard` (`600 ms` 0-RTT freeze buffer) & `WolTargetRegistry` control plane
pub struct StandbyDaemonController {
    role: DaemonRole,
    ipc_server: Arc<LocalIpcServer>,
    signal_client: Arc<StandbySignalClient>,
    desktop_bridge: Arc<HostDesktopBridge>,
    privacy_watchdog: Arc<PrivacyScreenWatchdog>,
    resources: Mutex<LazySessionResources>,
    migration_input_guard: Mutex<HostMigrationInputGuard>,
    wol_registry: WolTargetRegistry,
    udp_listen_port: u16,
    heartbeat_ticks: AtomicU64,
    wake_packets_rx: AtomicU64,
}

impl StandbyDaemonController {
    /// Creates a new controller initialized in zero-pool standby state (`allocated_pool_bytes() == 0`).
    pub fn new(
        role: DaemonRole,
        ipc_server: Arc<LocalIpcServer>,
        signal_endpoint_url: impl Into<String>,
        desktop_bridge: Arc<HostDesktopBridge>,
        privacy_watchdog: Arc<PrivacyScreenWatchdog>,
    ) -> Self {
        Self::with_options(
            role,
            ipc_server,
            signal_endpoint_url,
            desktop_bridge,
            privacy_watchdog,
            DEFAULT_MEDIA_UDP_PORT,
            SESSION_RECLAIM_DELAY_MS,
        )
    }

    /// Creates a controller with custom UDP wake port (`0` for ephemeral test binding) and
    /// configurable standby reclaim delay.
    pub fn with_options(
        role: DaemonRole,
        ipc_server: Arc<LocalIpcServer>,
        signal_endpoint_url: impl Into<String>,
        desktop_bridge: Arc<HostDesktopBridge>,
        privacy_watchdog: Arc<PrivacyScreenWatchdog>,
        udp_listen_port: u16,
        reclaim_delay_ms: u64,
    ) -> Self {
        Self {
            role,
            ipc_server,
            signal_client: Arc::new(StandbySignalClient::new(signal_endpoint_url)),
            desktop_bridge,
            privacy_watchdog,
            resources: Mutex::new(LazySessionResources::new(reclaim_delay_ms)),
            migration_input_guard: Mutex::new(HostMigrationInputGuard::new(0)),
            wol_registry: WolTargetRegistry::new(),
            udp_listen_port,
            heartbeat_ticks: AtomicU64::new(0),
            wake_packets_rx: AtomicU64::new(0),
        }
    }

    #[inline]
    pub const fn role(&self) -> DaemonRole {
        self.role
    }

    #[inline]
    pub fn ipc_server(&self) -> &Arc<LocalIpcServer> {
        &self.ipc_server
    }

    #[inline]
    pub fn signal_client(&self) -> &Arc<StandbySignalClient> {
        &self.signal_client
    }

    #[inline]
    pub fn desktop_bridge(&self) -> &Arc<HostDesktopBridge> {
        &self.desktop_bridge
    }

    #[inline]
    pub fn privacy_watchdog(&self) -> &Arc<PrivacyScreenWatchdog> {
        &self.privacy_watchdog
    }

    #[inline]
    pub fn heartbeat_ticks(&self) -> u64 {
        self.heartbeat_ticks.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn wake_packets_rx(&self) -> u64 {
        self.wake_packets_rx.load(Ordering::Relaxed)
    }

    /// Accesses the daemon's Wake-on-LAN control-plane target registry.
    #[inline]
    pub fn wol_registry(&self) -> &WolTargetRegistry {
        &self.wol_registry
    }

    /// Registers a validated offline host MAC & broadcast address for Wake-on-LAN control-plane wake.
    pub fn register_wol_target(
        &self,
        device_id: DeviceId,
        mac: [u8; 6],
        broadcast_addr: Option<SocketAddr>,
    ) -> Result<WolTargetEntry, WolError> {
        self.wol_registry.register(device_id, mac, broadcast_addr)
    }

    /// Triggers a 3-packet Wake-on-LAN magic burst for a registered `device_id`.
    pub fn trigger_wol_burst(
        &self,
        device_id: &DeviceId,
        interval: Duration,
    ) -> Result<WolBurstReport, WolError> {
        self.wol_registry.trigger_for_device(device_id, interval)
    }

    /// Enters the `600 ms` 0-RTT migration input freeze window for `session_id`.
    pub fn on_migration_start(&self, session_id: u32, path_state: PathState, now_ms: u64) {
        let mut guard = self
            .migration_input_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.on_migration_start(session_id, path_state, now_ms);
    }

    /// Submits an [`InputEvent`] through the daemon's `MigrationInputFreezeBuffer` & watchdog.
    pub fn submit_session_input(
        &self,
        event: InputEvent,
        now_ms: u64,
        injector: &dyn InputInjector,
    ) -> Result<FreezeSubmitOutcome, InputError> {
        let mut guard = self
            .migration_input_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.submit_input(event, now_ms, injector)
    }

    /// Completes 0-RTT migration, flushing buffered keys/deltas or releasing all keys on timeout.
    pub fn on_migration_complete(
        &self,
        now_ms: u64,
        injector: &dyn InputInjector,
    ) -> Result<FreezeFlushSummary, InputError> {
        let mut guard = self
            .migration_input_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.on_migration_complete(now_ms, injector)
    }

    /// Applies a transport [`NetworkPathEvent`] to the daemon's 0-RTT migration input guard.
    pub fn on_network_path_event(
        &self,
        event: &NetworkPathEvent,
        now_ms: u64,
        injector: &dyn InputInjector,
    ) -> Result<Option<FreezeFlushSummary>, InputError> {
        let mut guard = self
            .migration_input_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.on_network_path_event(event, now_ms, injector)
    }

    /// Ticks the `600 ms` migration freeze deadline or `300 ms` active watchdog.
    pub fn tick_migration_input(
        &self,
        now_ms: u64,
        injector: &dyn InputInjector,
    ) -> FreezeTickOutcome {
        let mut guard = self
            .migration_input_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.tick(now_ms, injector)
    }

    /// Returns `true` while 0-RTT migration input freeze protection is active.
    pub fn is_input_migration_frozen(&self) -> bool {
        let guard = self
            .migration_input_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.is_frozen()
    }

    /// Returns `true` if the 6.0 MiB `ArenaSlabPool` is currently mapped in memory.
    pub fn has_allocated_session_pool(&self) -> bool {
        self.resources
            .lock()
            .map(|r| r.slab_pool.is_some())
            .unwrap_or(false)
    }

    /// Returns currently allocated session pool bytes (`0` in standby; `6_291_456` when active).
    pub fn allocated_pool_bytes(&self) -> usize {
        self.resources
            .lock()
            .map(|r| {
                r.slab_pool
                    .as_ref()
                    .map_or(0, ArenaSlabPool::allocated_bytes)
            })
            .unwrap_or(0)
    }

    /// Returns the number of active streaming sessions tracked by the controller.
    pub fn active_sessions(&self) -> u32 {
        self.resources
            .lock()
            .map(|r| r.active_sessions)
            .unwrap_or(0)
    }

    /// Returns `(total_lazy_allocations, total_os_reclaims)` counters.
    pub fn pool_lifecycle_counts(&self) -> (u64, u64) {
        self.resources
            .lock()
            .map(|r| (r.total_allocations, r.total_reclaims))
            .unwrap_or((0, 0))
    }

    /// Lazily allocates the 6.0 MiB `ArenaSlabPool` when a streaming session begins.
    /// Returns the allocated pool size in bytes (`ArenaSlabPool::TOTAL_BYTES`).
    pub fn on_session_start(&self, _session_id: u32, _now_ms: u64) -> usize {
        let mut res = self.resources.lock().unwrap_or_else(|e| e.into_inner());
        res.active_sessions = res.active_sessions.saturating_add(1);
        res.standby_entered_at_ms = None;
        if res.slab_pool.is_none() {
            res.slab_pool = Some(ArenaSlabPool::new());
            res.total_allocations = res.total_allocations.saturating_add(1);
        }
        let active = res.active_sessions;
        let bytes = res
            .slab_pool
            .as_ref()
            .map_or(0, ArenaSlabPool::allocated_bytes);
        drop(res);
        self.ipc_server.set_active_sessions(active);
        bytes
    }

    /// Marks a streaming session ended. Once active sessions reach `0`, arms the 5-second standby
    /// reclamation timer and immediately releases privacy screen if active.
    pub fn on_session_end(&self, _session_id: u32, now_ms: u64) -> u32 {
        let mut res = self.resources.lock().unwrap_or_else(|e| e.into_inner());
        res.active_sessions = res.active_sessions.saturating_sub(1);
        let active = res.active_sessions;
        if active == 0 {
            res.standby_entered_at_ms = Some(now_ms);
        }
        drop(res);
        self.ipc_server.set_active_sessions(active);
        if active == 0 && self.privacy_watchdog.is_privacy_active() {
            self.privacy_watchdog
                .force_restore(PrivacyRestoreReason::NormalSessionEnd);
        }
        active
    }

    /// Drops and returns the 6.0 MiB `ArenaSlabPool` to the OS once the daemon has remained idle
    /// in standby for at least `reclaim_delay_ms` (default `5000 ms`).
    pub fn reclaim_if_idle(&self, now_ms: u64) -> bool {
        let mut res = self.resources.lock().unwrap_or_else(|e| e.into_inner());
        if res.active_sessions > 0 || res.slab_pool.is_none() {
            return false;
        }
        let Some(entered_at) = res.standby_entered_at_ms else {
            return false;
        };
        if now_ms.saturating_sub(entered_at) < res.reclaim_delay_ms {
            return false;
        }
        // Drop the 6.0 MiB slab pool so the allocator / OS immediately reclaims pages.
        res.slab_pool = None;
        res.standby_entered_at_ms = None;
        res.total_reclaims = res.total_reclaims.saturating_add(1);
        drop(res);
        trim_working_set_to_standby_budget();
        true
    }

    /// Immediately reclaims any idle session slab pool (used during graceful shutdown).
    pub fn force_reclaim_now(&self) -> bool {
        let mut res = self.resources.lock().unwrap_or_else(|e| e.into_inner());
        if res.slab_pool.is_some() {
            res.slab_pool = None;
            res.standby_entered_at_ms = None;
            res.total_reclaims = res.total_reclaims.saturating_add(1);
            drop(res);
            trim_working_set_to_standby_budget();
            return true;
        }
        false
    }

    /// Executes one standby `45s` signaling heartbeat encode + 8 KiB static ring-buffer enqueue &
    /// drain with **ZERO dynamic heap allocations**.
    #[inline]
    pub fn standby_heartbeat_tick_zero_alloc(
        &self,
        now_ms: u64,
        out_wire: &mut [u8; STANDBY_HEARTBEAT_FRAME_BYTES],
    ) -> Result<StandbyHeartbeatFrame, DaemonError> {
        let frame = self
            .signal_client
            .enqueue_standby_ping(now_ms)
            .map_err(|_| DaemonError::Ipc(ProtoError::BufferTooSmall { expected: 16, actual: 0 }))?;
        let drained = self
            .signal_client
            .drain_tx_heartbeat(out_wire)
            .map_err(|_| DaemonError::Ipc(ProtoError::BufferTooSmall { expected: 16, actual: 0 }))?;
        if !drained {
            return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
                expected: STANDBY_HEARTBEAT_FRAME_BYTES,
                actual: 0,
            }));
        }
        self.heartbeat_ticks.fetch_add(1, Ordering::Relaxed);
        Ok(frame)
    }

    /// Feeds a received 16-byte standby signaling pong frame through the 8 KiB RX ring buffer
    /// with **ZERO dynamic heap allocations**.
    #[inline]
    pub fn process_standby_pong_zero_alloc(
        &self,
        wire: &[u8; STANDBY_HEARTBEAT_FRAME_BYTES],
    ) -> Result<Option<StandbyHeartbeatFrame>, DaemonError> {
        self.signal_client
            .feed_rx_bytes(wire)
            .map_err(|_| DaemonError::Ipc(ProtoError::BufferTooSmall { expected: 16, actual: 0 }))?;
        self.signal_client
            .poll_rx_heartbeat()
            .map_err(|_| DaemonError::Ipc(ProtoError::InvalidSlot(0)))
    }

    fn bind_udp_wake_socket(&self) -> Result<SinglePortMux, DaemonError> {
        let mux = if self.udp_listen_port == 0 {
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
            SinglePortMux::bind_explicit(addr, DscpClass::Ef)
        } else {
            SinglePortMux::bind_stepping(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                self.udp_listen_port,
                MAX_MEDIA_UDP_PORT,
                DscpClass::Ef,
            )
        };
        mux.map_err(|err| DaemonError::Io(std::io::Error::other(err.to_string())))
    }

    /// Runs the single-threaded standby event loop multiplexing local IPC, UDP `47990` wake
    /// datagrams, `45s` coalesced standby heartbeats, and maintenance ticks.
    ///
    /// When `once == true`, binds listeners, executes a single standby heartbeat self-check,
    /// cleans up resources, and returns immediately (ideal for smoke verification & CI).
    pub async fn run_event_loop(
        &self,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
        once: bool,
    ) -> Result<(), DaemonError> {
        #[cfg(unix)]
        let ipc_listener = self.ipc_server.bind_unix()?;
        let udp_mux = self.bind_udp_wake_socket()?;

        let mut hb_wire = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
        let _ = self.standby_heartbeat_tick_zero_alloc(monotonic_now_ms(), &mut hb_wire)?;

        if once {
            self.force_reclaim_now();
            #[cfg(unix)]
            self.ipc_server.cleanup_unix_socket();
            return Ok(());
        }

        let mut heartbeat_interval =
            tokio::time::interval(Duration::from_secs(SIGNAL_HEARTBEAT_INTERVAL_SEC));
        heartbeat_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume immediate first tick (we already executed initial tick above).
        heartbeat_interval.tick().await;

        let mut maintenance_interval =
            tokio::time::interval(Duration::from_millis(STANDBY_MAINTENANCE_INTERVAL_MS));
        maintenance_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        maintenance_interval.tick().await;

        // Pre-allocated stack buffer for zero-heap-allocation idle UDP wake checks.
        let mut wake_buf = [0u8; 1536];

        // On macOS, ZeroBound.app runs ScreenCaptureKit + Metal + CGEventPost in-process
        // (`MacLiveHost.swift`) so TCC Screen Recording & Accessibility match the app bundle 100%.
        // On Windows/Linux, only interactive `UserAgent` hosts port 47990 — Session 0 `SystemService`
        // must never fight `zb-agent` for port 47990 (it only serves `\\.\pipe\zerobound-svc-v1` + SAS).
        let run_daemon_live_host = !once
            && !matches!(self.role, DaemonRole::SystemService)
            && (!cfg!(target_os = "macos")
                || std::env::var("ZB_STANDALONE_HOST").as_deref() == Ok("1"));
        if run_daemon_live_host {
            let live_ipc = Arc::clone(&self.ipc_server);
            let live_shutdown = shutdown_rx.clone();
            let live_port = self.ipc_server.host_config().listen_port;
            tokio::spawn(async move {
                crate::imp::live_host::run_live_host_listener(live_port, live_ipc, live_shutdown)
                    .await;
            });
        }

        #[cfg(unix)]
        loop {
            tokio::select! {
                accepted = ipc_listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let server = Arc::clone(&self.ipc_server);
                            tokio::spawn(async move {
                                let _ = server.serve_unix_connection(stream).await;
                            });
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "IPC accept error");
                        }
                    }
                }
                udp_res = udp_mux.socket().recv_from(&mut wake_buf) => {
                    if let Ok((len, _src)) = udp_res {
                        if len > 0 {
                            self.wake_packets_rx.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                _ = heartbeat_interval.tick() => {
                    let _ = self.standby_heartbeat_tick_zero_alloc(monotonic_now_ms(), &mut hb_wire);
                }
                _ = maintenance_interval.tick() => {
                    let now_ms = monotonic_now_ms();
                    let _ = self.privacy_watchdog.tick(now_ms);
                    let _ = self.reclaim_if_idle(now_ms);
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            let win_ipc = Arc::clone(&self.ipc_server);
            let win_shutdown = shutdown_rx.clone();
            tokio::spawn(async move {
                win_ipc.serve_windows_named_pipe(win_shutdown).await;
            });
        }

        #[cfg(not(unix))]
        loop {
            tokio::select! {
                udp_res = udp_mux.socket().recv_from(&mut wake_buf) => {
                    if let Ok((len, _src)) = udp_res {
                        if len > 0 {
                            self.wake_packets_rx.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                _ = heartbeat_interval.tick() => {
                    let _ = self.standby_heartbeat_tick_zero_alloc(monotonic_now_ms(), &mut hb_wire);
                }
                _ = maintenance_interval.tick() => {
                    let now_ms = monotonic_now_ms();
                    let _ = self.privacy_watchdog.tick(now_ms);
                    let _ = self.reclaim_if_idle(now_ms);
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }

        self.force_reclaim_now();
        #[cfg(unix)]
        self.ipc_server.cleanup_unix_socket();
        Ok(())
    }
}

/// Hints the OS to trim the standby working set after dropping session pools.
fn trim_working_set_to_standby_budget() {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn SetProcessWorkingSetSizeEx(
                h_process: *mut std::ffi::c_void,
                dw_minimum_working_set_size: usize,
                dw_maximum_working_set_size: usize,
                flags: u32,
            ) -> i32;
        }
        // SAFETY: Passing `usize::MAX` for both min and max trims pages from the current process
        // working set cleanly without invalidating any mapped memory.
        unsafe {
            let proc = GetCurrentProcess();
            let _ = SetProcessWorkingSetSizeEx(proc, usize::MAX, usize::MAX, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use zb_proto::{DeviceCode9, DeviceId};

    #[test]
    fn privacy_watchdog_timeout_and_cad_restore_meet_500ms_sla() {
        let cb_hits = Arc::new(AtomicUsize::new(0));
        let cb_hits_clone = Arc::clone(&cb_hits);
        let wd = PrivacyScreenWatchdog::with_restore_callback(
            PrivacyWatchdogConfig::default(),
            move |_reason| {
                cb_hits_clone.fetch_add(1, Ordering::Relaxed);
            },
        );

        // 1. Heartbeat timeout (5000 ms)
        wd.activate(1_000);
        assert!(wd.is_privacy_active());
        assert_eq!(wd.tick(5_999), None);
        assert!(wd.is_privacy_active());
        assert_eq!(wd.tick(6_000), Some(PrivacyRestoreReason::HeartbeatTimeout));
        assert!(!wd.is_privacy_active());
        assert_eq!(wd.restore_count(), 1);
        assert_eq!(cb_hits.load(Ordering::Relaxed), 1);
        assert!(wd.last_restore_latency_us() <= 500_000);

        // 2. 3x Ctrl+Alt+Del emergency exit
        wd.activate(20_000);
        assert!(!wd.on_cad_pressed(20_100));
        assert!(!wd.on_cad_pressed(20_400));
        assert!(wd.on_cad_pressed(20_800));
        assert!(!wd.is_privacy_active());
        assert_eq!(
            wd.last_restore_reason(),
            Some(PrivacyRestoreReason::EmergencyCtrlAltDel)
        );
        assert_eq!(wd.restore_count(), 2);
        assert_eq!(cb_hits.load(Ordering::Relaxed), 2);
        assert!(wd.last_restore_latency_us() <= 500_000);
    }

    #[test]
    fn lazy_arena_pool_allocates_on_session_start_and_reclaims_after_5s() {
        let bridge = Arc::new(HostDesktopBridge::new());
        let ipc = Arc::new(LocalIpcServer::new(
            DaemonRole::UserAgent,
            "/tmp/zb-lazy-pool-test.sock",
            DeviceId([1; 16]),
            Some(DeviceCode9(888_999_111)),
            "112233",
            Arc::clone(&bridge),
        ));
        let wd = Arc::new(PrivacyScreenWatchdog::default());
        let ctrl = StandbyDaemonController::with_options(
            DaemonRole::UserAgent,
            ipc,
            "wss://signal.zerobound.invalid/v1",
            bridge,
            wd,
            0,
            SESSION_RECLAIM_DELAY_MS,
        );

        assert!(!ctrl.has_allocated_session_pool());
        assert_eq!(ctrl.allocated_pool_bytes(), 0);

        let bytes = ctrl.on_session_start(42, 10_000);
        assert_eq!(bytes, ArenaSlabPool::TOTAL_BYTES);
        assert!(ctrl.has_allocated_session_pool());
        assert_eq!(ctrl.active_sessions(), 1);

        assert_eq!(ctrl.on_session_end(42, 12_000), 0);
        // Not reclaimed yet at +4999 ms
        assert!(!ctrl.reclaim_if_idle(16_999));
        assert!(ctrl.has_allocated_session_pool());

        // Reclaimed at +5000 ms
        assert!(ctrl.reclaim_if_idle(17_000));
        assert!(!ctrl.has_allocated_session_pool());
        assert_eq!(ctrl.allocated_pool_bytes(), 0);
        assert_eq!(ctrl.pool_lifecycle_counts(), (1, 1));
    }
}
