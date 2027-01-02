//! Client asynchronous session controller implementing `ClientRuntimeBridge`.
//!
//! Coordinates the complete client runtime lifecycle:
//! - Monotonic session ID allocation & multi-session table
//! - Strict stream config validation
//! - Real `zb-crypto` key agreement (`Spake2Pairer` for 6-digit PIN + `NoiseIkSession` 1-RTT
//!   handshake / X25519 ECDH key derivation + in-place `ZbAeadCipher` AEAD)
//! - Real `zb-net` single-port UDP `47990..=48010` multiplexing (`SinglePortMux` + `ArenaSlabPool`
//!   + `ClockSyncTracker` + 6-tier `FullWaterfallConnector` + `RelayUpgradeScheduler`)
//! - `zb-codec` capability negotiation (enforcing 0 B-frame `zero_reorder_delay`, YUV444/420,
//!   and `PathProfile::WanP2p` LTR) + strict `LatestFrameQueue` (`Depth <= 1`)
//! - `zb-audio` `AudioPathCoupler` (NetEQ/WSOLA + Opus In-Band FEC coupled to `PathProfile`)
//! - `zb-input` lock-free SPSC `0x03` input pipe + `CursorShapeCache` + `RelativeMouseHeuristic`
//!   + `TouchArbitrator` / `HudRuntimeEngine` + anti-stuck-key `release_all_keys()` on disconnect.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use zb_audio::{
    unpack_audio_packet, AudioFrameDuration, AudioPathCoupler, AudioUplinkPipeline,
    NetworkPathEvent as AudioNetworkPathEvent, OpusStreamCodec, WsolaSyncController,
    MAX_INTERLEAVED_SAMPLES,
};
use zb_codec::{
    CodecNegotiator, MediaNegotiationRequest, NegotiatedMediaPlan, PeerMediaCapabilities,
    MAX_ENCODER_FPS, MAX_ENCODER_HEIGHT, MAX_ENCODER_WIDTH,
};
use zb_crypto::{
    preferred_cipher_suite, validate_pairing_pin, LocalDeviceKeypair, NoiseHandshakeSession,
    NoiseIkSession, NoiseTransportKeys, Spake2Pairer, Spake2PairingSession, ZbAeadCipher,
};
use zb_input::{
    decode_cursor_shape_def_frame, HeuristicEvalResult, HudLayoutProfile, HudValidationError,
    RelativeHeuristicSample, TouchPointerEvent, TouchSurfaceSpec,
};
use zb_net::{
    is_global_unicast_ipv6, path_profile_for_path, ClockSyncTracker, DscpClass,
    FullWaterfallConnector, MuxCryptoSession, MuxError, MuxEvent, NatBehaviorType,
    PeerCandidateBundle, RelayUpgradeScheduler, SinglePortMux, WaterfallConnector,
    TELEMETRY_MSG_CLOCK_SYNC_REQ, TELEMETRY_MSG_CLOCK_SYNC_RESP,
};
use zb_proto::{
    parse_control_header, parse_cursor_update, parse_outer_header, parse_telemetry_packet,
    parse_video_header, slot_payload_slice, write_control_header, write_outer_header,
    write_telemetry_packet, ArenaSlabPool, ChannelId, ColorSpace, ControlFrameType,
    ControlStreamHeader, EncodingProfileMode, FrameTimestamp, NetPathType, OuterFlags, OuterHeader,
    OwnedSpscConsumer, OwnedSpscProducer, PacketSlot, PathProfile, PixelFormat, PrivacyCtrlFrame,
    PrivacyMode, PrivacyRestoreCode, PrivacyScreensaverStyle, SpscRingBuffer, VideoCodecType,
    DEFAULT_MEDIA_UDP_PORT, MAX_MEDIA_UDP_PORT, PRIVACY_CTRL_FRAME_BYTES,
    PRIVACY_FLAG_HEARTBEAT_KEEPALIVE, RELAY_SILENT_UPGRADE_INTERVAL_SEC,
};

use crate::contract::{
    ClientRuntimeBridge, FfiError, ZbCodecType, ZbInputEvent, ZbLinkBadge, ZbSessionMetrics,
    ZbStreamConfig,
};
use crate::imp::input_pipe::{
    create_session_input_pipe, ClientInputSubsystem, SessionInputConsumer, SessionInputProducer,
};
use crate::imp::surface::{
    SurfaceBindingSnapshot, SurfaceHandleBinding, ZeroCopyFrameDescriptor, ZeroCopyPresentPipeline,
};

/// Default timeout for completing the mandatory 1-RTT `Noise_IK` (+ optional `SPAKE2`) handshake.
pub const DEFAULT_HANDSHAKE_PROBE_MS: u64 = 1500;
/// Telemetry / `0x05` PTP-lite clock sync interval in milliseconds.
pub const TELEMETRY_TICK_INTERVAL_MS: u64 = 50;
/// Maximum time allowed for the disconnect release-all flush packet.
const DISCONNECT_FLUSH_TIMEOUT_MS: u64 = 100;
/// SPSC ring capacity for Client -> Host 10ms microphone uplink frames (640 ms headroom).
const MIC_SPSC_CAPACITY: usize = 64;
/// Exact 10 ms frame size at 48 kHz mono (`480` samples) / stereo (`960` samples).
const MIC_FRAME_SAMPLES_PER_CH: usize = 480;

#[derive(Clone, Copy)]
struct MicPcmFrame {
    channels: u8,
    sample_count: u16,
    samples: [f32; MAX_INTERLEAVED_SAMPLES],
}

impl Default for MicPcmFrame {
    fn default() -> Self {
        Self {
            channels: 1,
            sample_count: 0,
            samples: [0.0; MAX_INTERLEAVED_SAMPLES],
        }
    }
}

struct MicProducerGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> MicProducerGuard<'a> {
    #[inline]
    fn acquire(flag: &'a AtomicBool) -> Self {
        while flag
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self { flag }
    }
}

impl Drop for MicProducerGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

struct SessionMicProducer {
    producer: UnsafeCell<OwnedSpscProducer<MicPcmFrame, MIC_SPSC_CAPACITY>>,
    lock_flag: AtomicBool,
    notify: Arc<Notify>,
    enabled: AtomicBool,
}

// SAFETY: Concurrent callers synchronize exclusive `&mut OwnedSpscProducer` access via
// `MicProducerGuard` (`lock_flag`), while Producer <-> Consumer cross-thread safety is enforced
// by `SpscRingBuffer`'s Acquire/Release atomics.
unsafe impl Sync for SessionMicProducer {}

impl SessionMicProducer {
    fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn push_pcm_f32(&self, channels: u8, pcm: &[f32]) -> Result<usize, FfiError> {
        if !self.is_enabled() || pcm.is_empty() {
            return Ok(0);
        }
        if channels != 1 && channels != 2 {
            return Err(FfiError::ConnectFailed("invalid mic channel count".into()));
        }
        let frame_samples = MIC_FRAME_SAMPLES_PER_CH * usize::from(channels);
        if pcm.len() < frame_samples {
            return Ok(0);
        }
        let mut pushed = 0usize;
        {
            let _guard = MicProducerGuard::acquire(&self.lock_flag);
            // SAFETY: `MicProducerGuard` guarantees exclusive mutable access to `self.producer`.
            let prod = unsafe { &mut *self.producer.get() };
            for chunk in pcm.chunks_exact(frame_samples) {
                let mut frame = MicPcmFrame {
                    channels,
                    sample_count: chunk.len() as u16,
                    samples: [0.0; MAX_INTERLEAVED_SAMPLES],
                };
                frame.samples[..chunk.len()].copy_from_slice(chunk);
                if prod.try_push(frame).is_ok() {
                    pushed += 1;
                } else {
                    break;
                }
            }
        }
        if pushed > 0 {
            self.notify.notify_one();
        }
        Ok(pushed)
    }
}

struct SessionMicConsumer {
    consumer: OwnedSpscConsumer<MicPcmFrame, MIC_SPSC_CAPACITY>,
    notify: Arc<Notify>,
}

impl SessionMicConsumer {
    #[inline]
    fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    #[inline]
    fn has_pending(&self) -> bool {
        !self.consumer.is_empty()
    }

    #[inline]
    fn pop(&mut self) -> Option<MicPcmFrame> {
        self.consumer.try_pop()
    }
}

fn create_session_mic_pipe() -> (Arc<SessionMicProducer>, SessionMicConsumer) {
    let ring = SpscRingBuffer::<MicPcmFrame, MIC_SPSC_CAPACITY>::new();
    let (prod, cons) = ring.split_owned();
    let notify = Arc::new(Notify::new());
    (
        Arc::new(SessionMicProducer {
            producer: UnsafeCell::new(prod),
            lock_flag: AtomicBool::new(false),
            notify: Arc::clone(&notify),
            enabled: AtomicBool::new(false),
        }),
        SessionMicConsumer {
            consumer: cons,
            notify,
        },
    )
}

/// Configuration knobs for `ZbClientRuntime`.
#[derive(Clone)]
pub struct ClientRuntimeConfig {
    /// Local device long-term Ed25519 + X25519 identity keypair.
    pub local_keypair: Arc<LocalDeviceKeypair>,
    /// Local NAT behavior classification for 6-tier P2P waterfall selection.
    pub local_nat_type: NatBehaviorType,
    /// Local client hardware decode capabilities advertised during codec negotiation.
    pub client_capabilities: PeerMediaCapabilities,
    /// Default assumed host capabilities when signaling capability exchange hasn't occurred yet.
    pub default_host_capabilities: PeerMediaCapabilities,
    /// Maximum time to await a 1-RTT Noise_IK responder reply on `connect_host`.
    pub handshake_probe_timeout_ms: u64,
    /// Whether to prefer binding the default UDP media port range `47990..=48010` before falling
    /// back to an OS-assigned ephemeral UDP port.
    pub prefer_media_port_stepping: bool,
}

impl Default for ClientRuntimeConfig {
    fn default() -> Self {
        Self {
            local_keypair: Arc::new(LocalDeviceKeypair::generate()),
            local_nat_type: NatBehaviorType::FullConeNat1,
            client_capabilities: default_platform_client_capabilities(),
            default_host_capabilities: PeerMediaCapabilities::nvenc_turing_plus(),
            handshake_probe_timeout_ms: DEFAULT_HANDSHAKE_PROBE_MS,
            prefer_media_port_stepping: true,
        }
    }
}

fn default_platform_client_capabilities() -> PeerMediaCapabilities {
    #[cfg(target_os = "macos")]
    {
        PeerMediaCapabilities::apple_silicon_m3_plus_client()
    }
    #[cfg(target_os = "android")]
    {
        PeerMediaCapabilities::android_soc_420_only()
    }
    #[cfg(not(any(target_os = "macos", target_os = "android")))]
    {
        PeerMediaCapabilities::nvenc_turing_plus()
    }
}

/// Wait-free atomic storage backing `ZbSessionMetrics` snapshots.
struct SessionMetricsAtomics {
    session_id: u64,
    link_badge: AtomicU8,
    rtt_ms_bits: AtomicU32,
    pipeline_latency_ms_bits: AtomicU32,
    fps_bits: AtomicU32,
    bitrate_kbps: AtomicU32,
    packet_loss_pct_bits: AtomicU32,
    video_frames_received: AtomicU64,
    audio_packets_received: AtomicU64,
    telemetry_samples: AtomicU64,
    migrations_completed: AtomicU64,
}

impl SessionMetricsAtomics {
    fn new(session_id: u64, link_badge: ZbLinkBadge, initial_bitrate_kbps: u32) -> Self {
        Self {
            session_id,
            link_badge: AtomicU8::new(link_badge as u8),
            rtt_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            pipeline_latency_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            fps_bits: AtomicU32::new(0.0f32.to_bits()),
            bitrate_kbps: AtomicU32::new(initial_bitrate_kbps),
            packet_loss_pct_bits: AtomicU32::new(0.0f32.to_bits()),
            video_frames_received: AtomicU64::new(0),
            audio_packets_received: AtomicU64::new(0),
            telemetry_samples: AtomicU64::new(0),
            migrations_completed: AtomicU64::new(0),
        }
    }

    #[inline]
    fn set_link_badge(&self, badge: ZbLinkBadge) {
        self.link_badge.store(badge as u8, Ordering::Release);
    }

    #[inline]
    fn set_rtt_ms(&self, rtt_ms: f32) {
        self.rtt_ms_bits.store(rtt_ms.to_bits(), Ordering::Release);
    }

    #[inline]
    fn set_pipeline_latency_ms(&self, ms: f32) {
        self.pipeline_latency_ms_bits
            .store(ms.to_bits(), Ordering::Release);
    }

    #[inline]
    fn set_fps(&self, fps: f32) {
        self.fps_bits.store(fps.to_bits(), Ordering::Release);
    }

    #[inline]
    fn set_bitrate_kbps(&self, kbps: u32) {
        self.bitrate_kbps.store(kbps, Ordering::Release);
    }

    #[inline]
    fn set_packet_loss_pct(&self, pct: f32) {
        self.packet_loss_pct_bits
            .store(pct.to_bits(), Ordering::Release);
    }

    #[inline]
    fn snapshot(&self) -> ZbSessionMetrics {
        let badge = match self.link_badge.load(Ordering::Acquire) {
            0 => ZbLinkBadge::LanDirect,
            1 => ZbLinkBadge::Ipv6P2p,
            2 => ZbLinkBadge::NatPunchP2p,
            _ => ZbLinkBadge::RelayFallback,
        };
        ZbSessionMetrics {
            session_id: self.session_id,
            link_badge: badge,
            rtt_ms: f32::from_bits(self.rtt_ms_bits.load(Ordering::Acquire)),
            pipeline_latency_ms: f32::from_bits(
                self.pipeline_latency_ms_bits.load(Ordering::Acquire),
            ),
            fps: f32::from_bits(self.fps_bits.load(Ordering::Acquire)),
            bitrate_kbps: self.bitrate_kbps.load(Ordering::Acquire),
            packet_loss_pct: f32::from_bits(self.packet_loss_pct_bits.load(Ordering::Acquire)),
        }
    }
}

/// Diagnostic summary returned for a live session (for HUD, diagnostics & integration tests).
#[derive(Debug, Clone)]
pub struct ClientSessionInfo {
    pub session_id: u64,
    pub wire_session_id: u32,
    pub host_id: String,
    pub local_addr: SocketAddr,
    pub peer_addr: SocketAddr,
    pub net_path: NetPathType,
    pub path_profile: PathProfile,
    pub negotiated_codec: VideoCodecType,
    pub negotiated_pixel_format: PixelFormat,
    pub zero_reorder_delay: bool,
    pub enable_ltr: bool,
    pub audio_inband_fec_active: bool,
    pub noise_handshake_completed: bool,
    pub spake2_initiated: bool,
    pub surface: SurfaceBindingSnapshot,
    pub metrics: ZbSessionMetrics,
    pub input_pushed_total: u64,
    pub input_sent_total: u64,
    pub input_dropped_full_total: u64,
    pub release_all_sent: bool,
}

/// Active client session entry held in `ZbClientRuntime`.
struct ClientSessionEntry {
    session_id: u64,
    wire_session_id: u32,
    host_id: String,
    local_addr: SocketAddr,
    peer_addr: RwLock<SocketAddr>,
    net_path: AtomicU8,
    negotiated_plan: NegotiatedMediaPlan,
    audio_inband_fec_active: AtomicBool,
    noise_handshake_completed: bool,
    spake2_initiated: bool,
    surface: Arc<SurfaceHandleBinding>,
    input_producer: Arc<SessionInputProducer>,
    mic_producer: Arc<SessionMicProducer>,
    input_subsystem: RwLock<ClientInputSubsystem>,
    metrics: Arc<SessionMetricsAtomics>,
    input_sent_total: Arc<AtomicU64>,
    audio_uplink_sent_total: Arc<AtomicU64>,
    privacy_mode: AtomicU8,
    privacy_style: AtomicU8,
    privacy_block_local_input: AtomicBool,
    privacy_revision: AtomicU16,
    privacy_last_restore_code: AtomicU8,
    privacy_pending_tx: AtomicBool,
    privacy_notify: Arc<Notify>,
    privacy_frames_sent: Arc<AtomicU64>,
    release_all_sent: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    io_task: RwLock<Option<JoinHandle<()>>>,
}

impl ClientSessionEntry {
    fn current_net_path(&self) -> NetPathType {
        net_path_from_u8(self.net_path.load(Ordering::Acquire))
    }

    fn current_peer_addr(&self) -> SocketAddr {
        *self.peer_addr.read().unwrap_or_else(|e| e.into_inner())
    }

    fn info_snapshot(&self) -> ClientSessionInfo {
        let net_path = self.current_net_path();
        ClientSessionInfo {
            session_id: self.session_id,
            wire_session_id: self.wire_session_id,
            host_id: self.host_id.clone(),
            local_addr: self.local_addr,
            peer_addr: self.current_peer_addr(),
            net_path,
            path_profile: path_profile_for_path(net_path),
            negotiated_codec: self.negotiated_plan.selected_codec,
            negotiated_pixel_format: self.negotiated_plan.selected_pixel_format,
            zero_reorder_delay: self.negotiated_plan.encoder_config.zero_reorder_delay,
            enable_ltr: self.negotiated_plan.encoder_config.enable_ltr,
            audio_inband_fec_active: self.audio_inband_fec_active.load(Ordering::Acquire),
            noise_handshake_completed: self.noise_handshake_completed,
            spake2_initiated: self.spake2_initiated,
            surface: self.surface.snapshot(),
            metrics: self.metrics.snapshot(),
            input_pushed_total: self.input_producer.pushed_total(),
            input_sent_total: self.input_sent_total.load(Ordering::Acquire),
            input_dropped_full_total: self.input_producer.dropped_full_total(),
            release_all_sent: self.release_all_sent.load(Ordering::Acquire),
        }
    }
}

/// Production client session controller implementing `ClientRuntimeBridge`.
pub struct ZbClientRuntime {
    config: ClientRuntimeConfig,
    next_session_id: AtomicU64,
    sessions: RwLock<HashMap<u64, Arc<ClientSessionEntry>>>,
    peer_x25519_keys: RwLock<HashMap<String, [u8; 32]>>,
}

impl Default for ZbClientRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl ZbClientRuntime {
    /// Creates a new client runtime controller with default platform capabilities and a fresh
    /// Ed25519/X25519 device identity.
    pub fn new() -> Self {
        Self::with_config(ClientRuntimeConfig::default())
    }

    /// Creates a client runtime controller with explicit configuration.
    pub fn with_config(config: ClientRuntimeConfig) -> Self {
        Self {
            config,
            next_session_id: AtomicU64::new(1),
            sessions: RwLock::new(HashMap::new()),
            peer_x25519_keys: RwLock::new(HashMap::new()),
        }
    }

    /// Returns a reference to the local device keypair used for `Noise_IK` & `SPAKE2`.
    pub fn local_keypair(&self) -> &LocalDeviceKeypair {
        &self.config.local_keypair
    }

    /// Registers a known trusted host's X25519 static public key for `Noise_IK` handshakes.
    pub fn register_peer_x25519(&self, host_id: impl Into<String>, x25519_public: [u8; 32]) {
        let mut map = self
            .peer_x25519_keys
            .write()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(host_id.into(), x25519_public);
    }

    /// Returns the number of currently active client sessions.
    pub fn active_session_count(&self) -> usize {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Reads the latest wait-free `ZbSessionMetrics` snapshot for `session_id`.
    pub fn get_session_metrics(&self, session_id: u64) -> Result<ZbSessionMetrics, FfiError> {
        let session = self.get_session(session_id)?;
        Ok(session.metrics.snapshot())
    }

    /// Returns full diagnostic information for `session_id`.
    pub fn get_session_info(&self, session_id: u64) -> Result<ClientSessionInfo, FfiError> {
        let session = self.get_session(session_id)?;
        Ok(session.info_snapshot())
    }

    /// Detaches the native rendering surface from `session_id` without disconnecting the stream.
    pub fn detach_native_surface(&self, session_id: u64) -> Result<(), FfiError> {
        let session = self.get_session(session_id)?;
        session.surface.detach();
        Ok(())
    }

    /// Returns a direct handle to a session's lock-free `SessionInputProducer` for zero-overhead
    /// ultra-high-frequency input submission.
    pub fn session_input_producer(
        &self,
        session_id: u64,
    ) -> Result<Arc<SessionInputProducer>, FfiError> {
        let session = self.get_session(session_id)?;
        Ok(Arc::clone(&session.input_producer))
    }

    /// Loads a programmable game virtual HUD profile into the session's `zb-input` engine.
    pub fn load_session_hud(
        &self,
        session_id: u64,
        profile: HudLayoutProfile,
        surface: TouchSurfaceSpec,
    ) -> Result<(), FfiError> {
        let session = self.get_session(session_id)?;
        let mut sub = session
            .input_subsystem
            .write()
            .unwrap_or_else(|e| e.into_inner());
        sub.load_hud_profile(profile, surface)
            .map_err(|e: HudValidationError| {
                FfiError::ConnectFailed(format!("invalid HUD profile: {e}"))
            })
    }

    /// Evaluates the FPS relative mouse heuristic (`zb-input::RelativeMouseHeuristic`) for
    /// `session_id` and returns whether pointer lock should engage or disengage.
    pub fn evaluate_relative_mouse(
        &self,
        session_id: u64,
        sample: RelativeHeuristicSample,
    ) -> Result<HeuristicEvalResult, FfiError> {
        let session = self.get_session(session_id)?;
        let mut sub = session
            .input_subsystem
            .write()
            .unwrap_or_else(|e| e.into_inner());
        Ok(sub.relative_mouse.evaluate(sample))
    }

    /// Returns the number of cached hardware cursor shapes held by `session_id`.
    pub fn cached_cursor_shape_count(&self, session_id: u64) -> Result<usize, FfiError> {
        let session = self.get_session(session_id)?;
        let sub = session
            .input_subsystem
            .read()
            .unwrap_or_else(|e| e.into_inner());
        Ok(sub.cursor_cache.len())
    }

    /// Feeds a mobile/touch pointer event through `TouchArbitrator` + `HudRuntimeEngine` and
    /// pushes all generated remote input events into the session's lock-free SPSC queue.
    pub fn process_touch_event(
        &self,
        session_id: u64,
        event: TouchPointerEvent,
    ) -> Result<(usize, Option<f32>, Option<bool>), FfiError> {
        let session = self.get_session(session_id)?;
        let mut sub = session
            .input_subsystem
            .write()
            .unwrap_or_else(|e| e.into_inner());
        sub.process_touch_into_spsc(event, &session.input_producer)
    }

    /// Connects to a remote host using the full 6-tier `zb-net` P2P waterfall
    /// (`Tier 0 LanDirect` .. `Tier 5 WanRelayFallback`) before initializing the encrypted
    /// single-port session and media/audio/input pipelines.
    pub async fn connect_host_with_waterfall(
        &self,
        config: ZbStreamConfig,
        bundle: &PeerCandidateBundle,
        pin_code: Option<String>,
    ) -> Result<u64, FfiError> {
        validate_stream_config_params(&config)?;
        let connector = FullWaterfallConnector::new(false, self.config.local_nat_type);
        let (net_path, peer_addr) = connector
            .connect_waterfall(bundle, 0)
            .await
            .map_err(|e| FfiError::ConnectFailed(format!("waterfall failed: {e}")))?;

        self.establish_session(config, peer_addr, net_path, pin_code, None, Some(bundle.clone()))
            .await
    }

    /// Connects with pre-established `NoiseTransportKeys` (useful for deterministic end-to-end
    /// cryptographic testing where Noise_IK / SPAKE2 has already completed out-of-band).
    pub async fn connect_host_with_keys(
        &self,
        config: ZbStreamConfig,
        pin_code: Option<String>,
        transport_keys: NoiseTransportKeys,
    ) -> Result<u64, FfiError> {
        let peer_addr = validate_and_resolve_config(&config)?;
        let net_path = classify_net_path(peer_addr.ip());
        self.establish_session(
            config,
            peer_addr,
            net_path,
            pin_code,
            Some(transport_keys),
            None,
        )
        .await
    }

    /// Explicitly requests an immediate anti-stuck-key `release_all_keys()` reset frame on a live
    /// session (e.g. when the client window loses OS focus).
    pub fn release_all_keys(&self, session_id: u64) -> Result<usize, FfiError> {
        let session = self.get_session(session_id)?;
        {
            let mut sub = session
                .input_subsystem
                .write()
                .unwrap_or_else(|e| e.into_inner());
            sub.release_hud_controls(&session.input_producer);
        }
        let (held_keys, held_buttons) = session.input_producer.take_pressed_state_for_release();
        let mut released = 0usize;

        for hid in 0u8..=u8::MAX {
            if held_keys.is_pressed(hid) {
                let _ = session.input_producer.try_push(ZbInputEvent::Key {
                    hid_scancode: u32::from(hid),
                    pressed: false,
                    modifiers: 0,
                });
                released += 1;
            }
        }
        for btn in 0u8..8u8 {
            if (held_buttons & (1u8 << btn)) != 0 {
                let _ = session.input_producer.try_push(ZbInputEvent::MouseButton {
                    button: btn,
                    pressed: false,
                });
                released += 1;
            }
        }
        session.input_producer.wake_consumer();
        Ok(released)
    }

    /// Enables or disables Client -> Host `0x02` microphone uplink transmission on `session_id`.
    pub fn set_mic_enabled(&self, session_id: u64, enabled: bool) -> Result<(), FfiError> {
        let session = self.get_session(session_id)?;
        session.mic_producer.set_enabled(enabled);
        Ok(())
    }

    /// Pushes 48 kHz mono (`channels = 1`) or interleaved stereo (`channels = 2`) `f32` microphone
    /// PCM samples into the session's lock-free SPSC `0x02` uplink ring buffer.
    pub fn push_mic_pcm_f32(
        &self,
        session_id: u64,
        channels: u8,
        samples: &[f32],
    ) -> Result<usize, FfiError> {
        let session = self.get_session(session_id)?;
        session.mic_producer.push_pcm_f32(channels, samples)
    }

    /// Returns total encrypted `0x02` microphone uplink packets transmitted on `session_id`.
    pub fn audio_uplink_packets_sent(&self, session_id: u64) -> Result<u64, FfiError> {
        let session = self.get_session(session_id)?;
        Ok(session.audio_uplink_sent_total.load(Ordering::Acquire))
    }

    /// Sets the remote Host Privacy Mode (`Off` / `DisplayOff` / `Screensaver`) and visual
    /// screensaver style on `session_id`, queuing an encrypted `0x04` (`PrivacyScreenCtrl`)
    /// command frame and arming the `1500 ms` watchdog keepalive cadence when active.
    pub fn set_privacy_mode(
        &self,
        session_id: u64,
        mode: PrivacyMode,
        style: PrivacyScreensaverStyle,
        block_local_input: bool,
    ) -> Result<u16, FfiError> {
        let session = self.get_session(session_id)?;
        session.privacy_mode.store(mode as u8, Ordering::Release);
        session.privacy_style.store(style as u8, Ordering::Release);
        session
            .privacy_block_local_input
            .store(block_local_input, Ordering::Release);
        if mode.is_active() {
            session
                .privacy_last_restore_code
                .store(PrivacyRestoreCode::None as u8, Ordering::Release);
        }
        let rev = session.privacy_revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        session.privacy_pending_tx.store(true, Ordering::Release);
        session.privacy_notify.notify_one();
        Ok(rev)
    }

    /// Returns `(mode, style, last_restore_code, frames_sent)` for the session's Host Privacy Mode.
    pub fn get_privacy_state(
        &self,
        session_id: u64,
    ) -> Result<(PrivacyMode, PrivacyScreensaverStyle, PrivacyRestoreCode, u64), FfiError> {
        let session = self.get_session(session_id)?;
        let mode = PrivacyMode::from_u8(session.privacy_mode.load(Ordering::Acquire))
            .unwrap_or(PrivacyMode::Off);
        let style = PrivacyScreensaverStyle::from_u8(session.privacy_style.load(Ordering::Acquire))
            .unwrap_or(PrivacyScreensaverStyle::ObsidianShield);
        let reason =
            PrivacyRestoreCode::from_u8(session.privacy_last_restore_code.load(Ordering::Acquire))
                .unwrap_or(PrivacyRestoreCode::None);
        let sent = session.privacy_frames_sent.load(Ordering::Acquire);
        Ok((mode, style, reason, sent))
    }

    /// Helper to attach a surface given a raw `usize` address (used by FRB v2).
    pub fn attach_native_surface_addr(
        &self,
        session_id: u64,
        native_handle_addr: usize,
    ) -> Result<u64, FfiError> {
        let session = self.get_session(session_id)?;
        session.surface.attach_addr(native_handle_addr)
    }

    fn get_session(&self, session_id: u64) -> Result<Arc<ClientSessionEntry>, FfiError> {
        let guard = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&session_id)
            .cloned()
            .ok_or(FfiError::SessionNotFound(session_id))
    }

    fn resolve_peer_x25519(&self, host_id: &str) -> Result<[u8; 32], FfiError> {
        self.peer_x25519_keys
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(host_id)
            .copied()
            .ok_or_else(|| {
                FfiError::ConnectFailed(format!(
                    "unregistered peer X25519 public key for host '{host_id}'"
                ))
            })
    }

    async fn establish_session(
        &self,
        config: ZbStreamConfig,
        peer_addr: SocketAddr,
        net_path: NetPathType,
        pin_code: Option<String>,
        pre_negotiated_keys: Option<NoiseTransportKeys>,
        waterfall_bundle: Option<PeerCandidateBundle>,
    ) -> Result<u64, FfiError> {
        let path_profile = path_profile_for_path(net_path);
        let link_badge = ZbLinkBadge::from(net_path);

        // 1. Optional SPAKE2 6-digit PIN pairing initialization.
        let mut spake2_pairer: Option<Spake2Pairer> = None;
        let mut spake2_start_payload: Option<Vec<u8>> = None;
        if let Some(pin) = pin_code.as_deref() {
            validate_pairing_pin(pin)
                .map_err(|e| FfiError::ConnectFailed(format!("invalid pairing PIN: {e}")))?;
            let mut pairer = Spake2Pairer::new_client(
                pin,
                &self.config.local_keypair.device_id().0,
                config.host_id.as_bytes(),
            )
            .map_err(|e| FfiError::ConnectFailed(format!("SPAKE2 init failed: {e}")))?;
            let msg = pairer
                .start_message()
                .map_err(|e| FfiError::ConnectFailed(format!("SPAKE2 start failed: {e}")))?;
            spake2_start_payload = Some(msg);
            spake2_pairer = Some(pairer);
        }
        let spake2_initiated = spake2_start_payload.is_some();

        // 2. Negotiate hardware-only, 0 B-frame media plan via zb-codec.
        let negotiated_plan = negotiate_client_media_plan(
            &self.config.default_host_capabilities,
            &self.config.client_capabilities,
            &config,
            path_profile,
        )?;
        if !negotiated_plan.encoder_config.zero_reorder_delay
            || !negotiated_plan.hardware_decode_guaranteed
        {
            return Err(FfiError::ConnectFailed(
                "negotiated codec violated zero-reorder-delay or hardware-decode invariant".into(),
            ));
        }

        // 3. Couple audio NetEQ/WSOLA & Opus In-Band FEC with PathProfile via zb-audio.
        let audio_coupler = AudioPathCoupler::new(path_profile)
            .map_err(|e| FfiError::ConnectFailed(format!("audio coupler init failed: {e}")))?;
        let audio_inband_fec_active = audio_coupler.codec().is_inband_fec_active();

        // 4. Bind real local single-port UDP multiplexer socket via zb-net.
        let mux = bind_client_mux(peer_addr, self.config.prefer_media_port_stepping)?;
        let local_addr = mux.local_addr();
        let mux = Arc::new(mux);

        // 5. Establish authenticated AEAD session keys:
        //    Either use caller-supplied `NoiseTransportKeys` (out-of-band completed handshake),
        //    or execute the mandatory 1-RTT `Noise_IK` handshake (+ full SPAKE2 PIN confirmation
        //    when `pin_code` is provided). Zero static ECDH fallback or silent downgrade.
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (wire_session_id, tx_cipher, rx_cipher, noise_handshake_completed) =
            if let Some(keys) = pre_negotiated_keys {
                let (h2c, c2h) = keys
                    .build_ciphers()
                    .map_err(|e| FfiError::ConnectFailed(format!("AEAD build failed: {e}")))?;
                // Client sends with c2h, receives with h2c.
                (keys.session_id, c2h, h2c, true)
            } else {
                let peer_x25519 = self.resolve_peer_x25519(&config.host_id)?;
                establish_noise_handshake(
                    &mux,
                    peer_addr,
                    &self.config.local_keypair,
                    &peer_x25519,
                    spake2_pairer,
                    spake2_start_payload.as_deref(),
                    self.config.handshake_probe_timeout_ms,
                    session_id,
                )
                .await?
            };

        let crypto_session = MuxCryptoSession::new(
            wire_session_id,
            false, // Client -> Host direction (dir_h2c = false)
            0,
            tx_cipher,
            rx_cipher,
            peer_addr,
        );

        // 6. Initialize zero-copy surface binding, Depth<=1 decode-to-present queue,
        //    lock-free SPSC input ring buffer, and atomic metrics.
        let surface = Arc::new(SurfaceHandleBinding::new(config.width, config.height));
        let present_pipeline = ZeroCopyPresentPipeline::new(Arc::clone(&surface));
        let ack_cursor_hash = Arc::new(AtomicU16::new(0));
        let input_sent_total = Arc::new(AtomicU64::new(0));
        let (input_producer, input_consumer) =
            create_session_input_pipe(Arc::clone(&ack_cursor_hash), Arc::clone(&input_sent_total));
        let (mic_producer, mic_consumer) = create_session_mic_pipe();
        let audio_uplink_sent_total = Arc::new(AtomicU64::new(0));
        let metrics = Arc::new(SessionMetricsAtomics::new(
            session_id,
            link_badge,
            negotiated_plan.encoder_config.bitrate_kbps,
        ));
        let release_all_sent = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let entry = Arc::new(ClientSessionEntry {
            session_id,
            wire_session_id,
            host_id: config.host_id,
            local_addr,
            peer_addr: RwLock::new(peer_addr),
            net_path: AtomicU8::new(net_path as u8),
            negotiated_plan: negotiated_plan.clone(),
            audio_inband_fec_active: AtomicBool::new(audio_inband_fec_active),
            noise_handshake_completed,
            spake2_initiated,
            surface: Arc::clone(&surface),
            input_producer: Arc::clone(&input_producer),
            mic_producer: Arc::clone(&mic_producer),
            input_subsystem: RwLock::new(ClientInputSubsystem::new(config.width, config.height)),
            metrics: Arc::clone(&metrics),
            input_sent_total: Arc::clone(&input_sent_total),
            audio_uplink_sent_total: Arc::clone(&audio_uplink_sent_total),
            privacy_mode: AtomicU8::new(PrivacyMode::Off as u8),
            privacy_style: AtomicU8::new(PrivacyScreensaverStyle::ObsidianShield as u8),
            privacy_block_local_input: AtomicBool::new(true),
            privacy_revision: AtomicU16::new(0),
            privacy_last_restore_code: AtomicU8::new(PrivacyRestoreCode::None as u8),
            privacy_pending_tx: AtomicBool::new(false),
            privacy_notify: Arc::new(Notify::new()),
            privacy_frames_sent: Arc::new(AtomicU64::new(0)),
            release_all_sent: Arc::clone(&release_all_sent),
            shutdown_tx,
            io_task: RwLock::new(None),
        });

        let audio_uplink = AudioUplinkPipeline::new(path_profile, AudioFrameDuration::Ms10)
            .map_err(|e| FfiError::ConnectFailed(format!("audio uplink init failed: {e}")))?;

        let task_ctx = SessionIoTaskContext {
            entry: Arc::clone(&entry),
            mux,
            crypto_session,
            input_consumer,
            mic_consumer,
            audio_uplink,
            ack_cursor_hash,
            present_pipeline,
            audio_coupler,
            audio_enabled: config.audio_enabled,
            stream_width: config.width,
            stream_height: config.height,
            negotiated_codec: negotiated_plan.selected_codec,
            negotiated_pixel_format: negotiated_plan.selected_pixel_format,
            local_nat_type: self.config.local_nat_type,
            waterfall_bundle,
            shutdown_rx,
        };

        let join_handle = tokio::spawn(run_session_io_loop(task_ctx));
        {
            let mut slot = entry.io_task.write().unwrap_or_else(|e| e.into_inner());
            *slot = Some(join_handle);
        }

        {
            let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            map.insert(session_id, entry);
        }

        Ok(session_id)
    }
}

#[async_trait::async_trait]
impl ClientRuntimeBridge for ZbClientRuntime {
    async fn connect_host(
        &self,
        config: ZbStreamConfig,
        pin_code: Option<String>,
    ) -> Result<u64, FfiError> {
        let peer_addr = validate_and_resolve_config(&config)?;
        let net_path = classify_net_path(peer_addr.ip());
        self.establish_session(config, peer_addr, net_path, pin_code, None, None)
            .await
    }

    fn attach_native_surface(
        &self,
        session_id: u64,
        native_handle: *mut c_void,
    ) -> Result<(), FfiError> {
        if native_handle.is_null() {
            return Err(FfiError::InvalidSurfaceHandle);
        }
        let session = self.get_session(session_id)?;
        session.surface.attach(native_handle)?;
        Ok(())
    }

    fn push_input_event(&self, session_id: u64, event: ZbInputEvent) -> Result<(), FfiError> {
        let session = self.get_session(session_id)?;
        session.input_producer.try_push(event)
    }

    fn disconnect_host(&self, session_id: u64) -> Result<(), FfiError> {
        let session = {
            let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            map.remove(&session_id)
                .ok_or(FfiError::SessionNotFound(session_id))?
        };

        // 1. Release any virtual HUD controls into the input queue before shutdown.
        {
            let mut sub = session
                .input_subsystem
                .write()
                .unwrap_or_else(|e| e.into_inner());
            sub.release_hud_controls(&session.input_producer);
        }

        // 2. Immediately detach the native rendering surface so no further frames present to a
        //    potentially destroyed window/layer handle.
        session.surface.detach();

        // 3. Signal graceful shutdown; the IO task wakes immediately, transmits the encrypted
        //    `0x03` anti-stuck-key `INPUT_EV_RELEASE_ALL` frame (including explicit key-up entries
        //    for all held keys), and drops its ArenaSlabPool + socket.
        let _ = session.shutdown_tx.send(true);
        session.input_producer.wake_consumer();

        // Keep JoinHandle dropped cleanly (detached to finish its microsecond release-all send
        // and self-exit within DISCONNECT_FLUSH_TIMEOUT_MS).
        let _ = session
            .io_task
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        Ok(())
    }
}

impl Drop for ZbClientRuntime {
    fn drop(&mut self) {
        let sessions: Vec<Arc<ClientSessionEntry>> = {
            let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, s)| s).collect()
        };
        for session in sessions {
            session.surface.detach();
            let _ = session.shutdown_tx.send(true);
            session.input_producer.wake_consumer();
            if let Some(handle) = session
                .io_task
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                handle.abort();
            }
        }
    }
}

struct SessionIoTaskContext {
    entry: Arc<ClientSessionEntry>,
    mux: Arc<SinglePortMux>,
    crypto_session: MuxCryptoSession,
    input_consumer: SessionInputConsumer,
    mic_consumer: SessionMicConsumer,
    audio_uplink: AudioUplinkPipeline,
    ack_cursor_hash: Arc<AtomicU16>,
    present_pipeline: ZeroCopyPresentPipeline,
    audio_coupler: AudioPathCoupler,
    audio_enabled: bool,
    stream_width: u32,
    stream_height: u32,
    negotiated_codec: VideoCodecType,
    negotiated_pixel_format: PixelFormat,
    local_nat_type: NatBehaviorType,
    waterfall_bundle: Option<PeerCandidateBundle>,
    shutdown_rx: watch::Receiver<bool>,
}

async fn run_session_io_loop(mut ctx: SessionIoTaskContext) {
    // Pre-allocate the 6 MB zero-allocation hot-path ArenaSlabPool for this session.
    // Automatically freed back to the OS when this task exits on disconnect.
    let mut tx_pool = ArenaSlabPool::new();
    let mut rx_slot = PacketSlot::default();
    let mut clock_sync = ClockSyncTracker::new();
    let mut relay_upgrader = RelayUpgradeScheduler::new(now_unix_ms());
    let mut last_relay_notice_ms = now_unix_ms();
    let mut audio_pcm_scratch = [0.0f32; MAX_INTERLEAVED_SAMPLES];
    let mut telemetry_seq = 0u32;

    let session_start = Instant::now();
    let mut last_fps_window = session_start;
    let mut frames_in_window = 0u32;
    let mut bytes_in_window = 0u64;
    let mut last_video_frame_id: Option<u32> = None;
    let mut total_expected_frames = 0u64;
    let mut total_lost_frames = 0u64;

    let input_notify = ctx.input_consumer.notifier();
    let mic_notify = ctx.mic_consumer.notifier();
    let privacy_notify = Arc::clone(&ctx.entry.privacy_notify);
    let mut ctrl_stream_seq = 0u32;
    let mut last_privacy_keepalive_ms = 0u64;
    let mut telemetry_interval =
        tokio::time::interval(Duration::from_millis(TELEMETRY_TICK_INTERVAL_MS));
    telemetry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        // Check immediate shutdown before awaiting.
        if *ctx.shutdown_rx.borrow() {
            break;
        }

        // Fast drain any pending high-priority `0x03` input events before entering select.
        if ctx.input_consumer.has_pending() {
            flush_pending_input_batches(&mut ctx, &mut tx_pool, session_start).await;
            continue;
        }
        if ctx.entry.privacy_pending_tx.swap(false, Ordering::AcqRel) {
            send_privacy_control_frame(&mut ctx, &mut tx_pool, &mut ctrl_stream_seq, false).await;
            last_privacy_keepalive_ms = session_start.elapsed().as_millis() as u64;
        }
        if ctx.mic_consumer.has_pending() {
            flush_pending_mic_uplink(&mut ctx, &mut tx_pool, session_start).await;
        }

        tokio::select! {
            biased;

            // Priority 0: Session disconnect / shutdown.
            changed = ctx.shutdown_rx.changed() => {
                if changed.is_err() || *ctx.shutdown_rx.borrow() {
                    break;
                }
            }

            // Priority 1: `0x03` Realtime input (highest network priority, urgent bypass).
            _ = input_notify.notified() => {
                flush_pending_input_batches(&mut ctx, &mut tx_pool, session_start).await;
            }

            // Priority 1.2: `0x04` Host Privacy Mode state changes (immediate control dispatch).
            _ = privacy_notify.notified() => {
                if ctx.entry.privacy_pending_tx.swap(false, Ordering::AcqRel) {
                    send_privacy_control_frame(&mut ctx, &mut tx_pool, &mut ctrl_stream_seq, false).await;
                    last_privacy_keepalive_ms = session_start.elapsed().as_millis() as u64;
                }
            }

            // Priority 1.5: `0x02` Client -> Host microphone voice uplink (zero-alloc AEAD TX).
            _ = mic_notify.notified() => {
                flush_pending_mic_uplink(&mut ctx, &mut tx_pool, session_start).await;
            }

            // Priority 2: Inbound single-port UDP `47990` datagrams (video/audio/cursor/telemetry).
            recv_res = ctx.mux.recv_dispatch_slot(&mut rx_slot, Some(&mut ctx.crypto_session)) => {
                match recv_res {
                    Ok(MuxEvent::EncryptedData { channel, payload_len, src, migrated, .. }) => {
                        let now_us = session_start.elapsed().as_micros() as u64;
                        if migrated {
                            handle_zero_rtt_migration(&mut ctx, src, &mut relay_upgrader);
                        }
                        if let Ok(payload) = slot_payload_slice(&rx_slot) {
                            let valid_payload = &payload[..payload_len.min(payload.len())];
                            match channel {
                                ChannelId::VideoStream => {
                                    handle_inbound_video(
                                        &mut ctx,
                                        valid_payload,
                                        now_us,
                                        &mut last_video_frame_id,
                                        &mut total_expected_frames,
                                        &mut total_lost_frames,
                                        &mut frames_in_window,
                                        &mut bytes_in_window,
                                        &mut last_fps_window,
                                    );
                                }
                                ChannelId::AudioStream => {
                                    handle_inbound_audio(
                                        &mut ctx,
                                        valid_payload,
                                        &mut audio_pcm_scratch,
                                    );
                                }
                                ChannelId::RealtimeInput => {
                                    handle_inbound_cursor(&ctx, valid_payload);
                                }
                                ChannelId::ProbeHeartbeat => {
                                    handle_inbound_telemetry(
                                        &mut ctx,
                                        valid_payload,
                                        now_us,
                                        &mut clock_sync,
                                    );
                                }
                                ChannelId::ReliableControl => {
                                    handle_inbound_reliable_control(&ctx, valid_payload);
                                }
                                ChannelId::Handshake
                                | ChannelId::PunchProbe => {}
                            }
                        }
                    }
                    Ok(MuxEvent::Handshake { .. } | MuxEvent::PunchProbe { .. }) => {}
                    Err(MuxError::SessionMismatch { .. }) | Err(_) => {
                        // Silently drop unauthenticated, replayed, or malformed datagrams
                        // per zero-trust single-port mux rules.
                    }
                }
            }

            // Priority 3: Periodic 50ms `0x05` PTP-lite clock sync & telemetry probe.
            _ = telemetry_interval.tick() => {
                telemetry_seq = telemetry_seq.wrapping_add(1);
                let now_us = session_start.elapsed().as_micros() as u64;
                let req = ClockSyncTracker::build_sync_request(telemetry_seq, now_us);
                let peer = ctx.crypto_session.active_peer_addr();
                let _ = ctx
                    .mux
                    .send_encrypted_from_pool(
                        &mut tx_pool,
                        &mut ctx.crypto_session,
                        ChannelId::ProbeHeartbeat,
                        false,
                        peer,
                        |dst| {
                            write_telemetry_packet(&req, dst).map_err(MuxError::Proto)
                        },
                    )
                    .await;

                // Keep Host's 5000ms privacy watchdog alive every 1500ms while privacy mode is active.
                let active_priv =
                    PrivacyMode::from_u8(ctx.entry.privacy_mode.load(Ordering::Acquire))
                        .unwrap_or(PrivacyMode::Off);
                let elapsed_ms = session_start.elapsed().as_millis() as u64;
                if active_priv.is_active()
                    && elapsed_ms.saturating_sub(last_privacy_keepalive_ms) >= 1_500
                {
                    send_privacy_control_frame(&mut ctx, &mut tx_pool, &mut ctrl_stream_seq, true)
                        .await;
                    last_privacy_keepalive_ms = elapsed_ms;
                }

                // Check Relay -> P2P silent background upgrade eligibility (30s interval).
                let current_path = ctx.entry.current_net_path();
                let now_ms = now_unix_ms();
                if relay_upgrader.should_attempt_upgrade(current_path, now_ms) {
                    if let Some(bundle) = ctx.waterfall_bundle.clone() {
                        let connector = FullWaterfallConnector::new(false, ctx.local_nat_type);
                        if let Some((path_evt, _)) = relay_upgrader
                            .attempt_silent_upgrade(
                                &connector,
                                ctx.mux.socket(),
                                &bundle,
                                ctx.entry.wire_session_id,
                                now_ms,
                            )
                            .await
                        {
                            ctx.crypto_session.set_active_peer_addr(path_evt.peer_addr);
                            handle_zero_rtt_migration(
                                &mut ctx,
                                path_evt.peer_addr,
                                &mut relay_upgrader,
                            );
                        }
                    } else if now_ms.saturating_sub(last_relay_notice_ms)
                        >= RELAY_SILENT_UPGRADE_INTERVAL_SEC * 1000
                    {
                        last_relay_notice_ms = now_ms;
                        tracing::debug!(
                            session_id = ctx.entry.session_id,
                            "relay session eligible for background 30s silent P2P upgrade (awaiting fresh signaling bundle)"
                        );
                    }
                }
            }
        }
    }

    // Graceful disconnect path: drain any remaining input events and transmit a mandatory
    // anti-stuck-key `INPUT_EV_RELEASE_ALL` frame over Channel `0x03` before releasing resources.
    let (held_keys, held_buttons) = ctx.entry.input_producer.take_pressed_state_for_release();
    let peer = ctx.crypto_session.active_peer_addr();
    let now_us = session_start.elapsed().as_micros() as u64;

    let _ = tokio::time::timeout(
        Duration::from_millis(DISCONNECT_FLUSH_TIMEOUT_MS),
        ctx.mux.send_encrypted_from_pool(
            &mut tx_pool,
            &mut ctx.crypto_session,
            ChannelId::RealtimeInput,
            true,
            peer,
            |dst| {
                ctx.input_consumer
                    .encode_release_all_packet(now_us, &held_keys, held_buttons, dst)
                    .map_err(MuxError::Proto)
            },
        ),
    )
    .await;

    ctx.entry.release_all_sent.store(true, Ordering::Release);
}

async fn send_privacy_control_frame(
    ctx: &mut SessionIoTaskContext,
    tx_pool: &mut ArenaSlabPool,
    ctrl_stream_seq: &mut u32,
    is_keepalive: bool,
) {
    let mode = PrivacyMode::from_u8(ctx.entry.privacy_mode.load(Ordering::Acquire))
        .unwrap_or(PrivacyMode::Off);
    let style = PrivacyScreensaverStyle::from_u8(ctx.entry.privacy_style.load(Ordering::Acquire))
        .unwrap_or(PrivacyScreensaverStyle::ObsidianShield);
    let block_local = ctx.entry.privacy_block_local_input.load(Ordering::Acquire);
    let rev = ctx.entry.privacy_revision.load(Ordering::Acquire);
    let mut frame = PrivacyCtrlFrame::command(mode, style, block_local, rev);
    if is_keepalive {
        frame.flags |= PRIVACY_FLAG_HEARTBEAT_KEEPALIVE;
    }
    *ctrl_stream_seq = ctrl_stream_seq.wrapping_add(1);
    let seq = *ctrl_stream_seq;
    let hdr = ControlStreamHeader {
        conv_seq: seq,
        unacked_sn: 0,
        stream_id: 0,
        wnd: 64,
        payload_len: PRIVACY_CTRL_FRAME_BYTES as u16,
        arq_cmd: 0,
        frame_type: ControlFrameType::PrivacyScreenCtrl as u8,
    };
    let peer = ctx.crypto_session.active_peer_addr();
    let res = ctx
        .mux
        .send_encrypted_from_pool(
            tx_pool,
            &mut ctx.crypto_session,
            ChannelId::ReliableControl,
            false,
            peer,
            |dst| {
                let hdr_len = write_control_header(&hdr, dst).map_err(MuxError::Proto)?;
                let body_len = frame
                    .encode(&mut dst[hdr_len..])
                    .map_err(MuxError::Proto)?;
                Ok(hdr_len + body_len)
            },
        )
        .await;
    if res.is_ok() {
        ctx.entry.privacy_frames_sent.fetch_add(1, Ordering::Relaxed);
    }
}

fn handle_inbound_reliable_control(ctx: &SessionIoTaskContext, payload: &[u8]) {
    let Ok((hdr, body)) = parse_control_header(payload) else {
        return;
    };
    if hdr.frame_type == ControlFrameType::PrivacyScreenCtrl as u8 {
        if let Ok(frame) = PrivacyCtrlFrame::decode(body) {
            ctx.entry
                .privacy_mode
                .store(frame.mode as u8, Ordering::Release);
            ctx.entry
                .privacy_style
                .store(frame.style as u8, Ordering::Release);
            ctx.entry
                .privacy_last_restore_code
                .store(frame.restore_code as u8, Ordering::Release);
        }
    }
}

async fn flush_pending_mic_uplink(
    ctx: &mut SessionIoTaskContext,
    tx_pool: &mut ArenaSlabPool,
    session_start: Instant,
) {
    let peer = ctx.crypto_session.active_peer_addr();
    while let Some(frame) = ctx.mic_consumer.pop() {
        if !ctx.entry.mic_producer.is_enabled() {
            continue;
        }
        let sample_len = usize::from(frame.sample_count).min(MAX_INTERLEAVED_SAMPLES);
        let now_us = session_start.elapsed().as_micros() as u64;
        let send_res = ctx
            .mux
            .send_encrypted_from_pool(
                tx_pool,
                &mut ctx.crypto_session,
                ChannelId::AudioStream,
                false,
                peer,
                |dst| {
                    ctx.audio_uplink
                        .encode_and_packetize_f32(
                            frame.channels,
                            &frame.samples[..sample_len],
                            now_us,
                            dst,
                        )
                        .map_err(|_| {
                            MuxError::Proto(zb_proto::ProtoError::BufferTooSmall {
                                expected: 32,
                                actual: dst.len(),
                            })
                        })
                },
            )
            .await;
        if send_res.is_ok() {
            ctx.entry
                .audio_uplink_sent_total
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

async fn flush_pending_input_batches(
    ctx: &mut SessionIoTaskContext,
    tx_pool: &mut ArenaSlabPool,
    session_start: Instant,
) {
    let peer = ctx.crypto_session.active_peer_addr();
    while ctx.input_consumer.has_pending() {
        let now_us = session_start.elapsed().as_micros() as u64;
        let send_res = ctx
            .mux
            .send_encrypted_from_pool(
                tx_pool,
                &mut ctx.crypto_session,
                ChannelId::RealtimeInput,
                true,
                peer,
                |dst| match ctx.input_consumer.encode_next_batch(now_us, dst) {
                    Ok(Some((written, _))) => Ok(written),
                    Ok(None) => Ok(0),
                    Err(e) => Err(MuxError::Proto(e)),
                },
            )
            .await;

        if send_res.is_err() {
            break;
        }
    }
}

fn handle_zero_rtt_migration(
    ctx: &mut SessionIoTaskContext,
    new_peer_addr: SocketAddr,
    relay_upgrader: &mut RelayUpgradeScheduler,
) {
    {
        let mut peer_lock = ctx.entry.peer_addr.write().unwrap_or_else(|e| e.into_inner());
        *peer_lock = new_peer_addr;
    }
    let new_path = classify_net_path(new_peer_addr.ip());
    ctx.entry.net_path.store(new_path as u8, Ordering::Release);
    ctx.entry
        .metrics
        .set_link_badge(ZbLinkBadge::from(new_path));
    ctx.entry
        .metrics
        .migrations_completed
        .fetch_add(1, Ordering::Relaxed);

    let new_profile = path_profile_for_path(new_path);
    let rtt_ms = f32::from_bits(ctx.entry.metrics.rtt_ms_bits.load(Ordering::Acquire)) as u16;
    let loss_permille =
        (f32::from_bits(ctx.entry.metrics.packet_loss_pct_bits.load(Ordering::Acquire)) * 10.0)
            as u16;
    let audio_evt = match new_profile {
        PathProfile::Lan { .. } => AudioNetworkPathEvent::lan(loss_permille.min(1000), rtt_ms),
        PathProfile::WanP2p { .. } => {
            AudioNetworkPathEvent::wan_p2p(loss_permille.min(1000), rtt_ms)
        }
    };
    if let Ok(state) = ctx.audio_coupler.on_network_path_event(audio_evt) {
        ctx.entry
            .audio_inband_fec_active
            .store(state.inband_fec_active, Ordering::Release);
    }
    let _ = ctx.audio_uplink.apply_path_profile(new_profile);
    relay_upgrader.on_network_change();
}

#[allow(clippy::too_many_arguments)]
fn handle_inbound_video(
    ctx: &mut SessionIoTaskContext,
    payload: &[u8],
    now_us: u64,
    last_video_frame_id: &mut Option<u32>,
    total_expected_frames: &mut u64,
    total_lost_frames: &mut u64,
    frames_in_window: &mut u32,
    bytes_in_window: &mut u64,
    last_fps_window: &mut Instant,
) {
    let Ok((hdr, slice_body)) = parse_video_header(payload) else {
        return;
    };

    ctx.entry
        .metrics
        .video_frames_received
        .fetch_add(1, Ordering::Relaxed);

    // Track frame continuity for packet loss estimation.
    if let Some(prev_id) = *last_video_frame_id {
        let delta = hdr.frame_id.wrapping_sub(prev_id);
        if delta > 0 && delta < 10_000 {
            *total_expected_frames += u64::from(delta);
            if delta > 1 {
                *total_lost_frames += u64::from(delta - 1);
            }
            let loss_pct = if *total_expected_frames > 0 {
                (*total_lost_frames as f32 * 100.0) / (*total_expected_frames as f32)
            } else {
                0.0
            };
            ctx.entry.metrics.set_packet_loss_pct(loss_pct);
        }
    } else {
        *total_expected_frames = 1;
    }
    *last_video_frame_id = Some(hdr.frame_id);

    // Push frame descriptor into strict Depth<=1 zero-copy LatestFrameQueue and present immediately.
    let desc = ZeroCopyFrameDescriptor {
        frame_id: hdr.frame_id,
        width: ctx.stream_width,
        height: ctx.stream_height,
        codec: ctx.negotiated_codec,
        pixel_format: ctx.negotiated_pixel_format,
        color_space: ColorSpace::Bt709Limited,
        timestamp: FrameTimestamp {
            capture_start_us: hdr.capture_ts_us,
            capture_done_us: hdr.capture_ts_us,
            encode_done_us: now_us,
            frame_seq: u64::from(hdr.frame_id),
        },
        slice_count: hdr.slice_idx.saturating_add(1),
        is_idr: (hdr.codec_flags & 0x01) != 0,
        payload_bytes: slice_body.len() as u32,
    };
    let _evicted = ctx.present_pipeline.submit_decoded_frame(desc);
    let _ = ctx.present_pipeline.present_latest();

    // Update rolling FPS & bitrate metrics every >= 250ms.
    *frames_in_window = frames_in_window.saturating_add(1);
    *bytes_in_window = bytes_in_window.saturating_add(payload.len() as u64);
    let elapsed_secs = last_fps_window.elapsed().as_secs_f32();
    if elapsed_secs >= 0.25 {
        let fps = (*frames_in_window as f32) / elapsed_secs;
        let kbps = (((*bytes_in_window as f32) * 8.0) / (elapsed_secs * 1000.0)) as u32;
        ctx.entry.metrics.set_fps(fps);
        if kbps > 0 {
            ctx.entry.metrics.set_bitrate_kbps(kbps);
        }
        *frames_in_window = 0;
        *bytes_in_window = 0;
        *last_fps_window = Instant::now();
    }
}

fn handle_inbound_audio(
    ctx: &mut SessionIoTaskContext,
    payload: &[u8],
    pcm_scratch: &mut [f32; MAX_INTERLEAVED_SAMPLES],
) {
    if !ctx.audio_enabled {
        return;
    }
    let Ok(parsed) = unpack_audio_packet(payload) else {
        return;
    };
    ctx.entry
        .metrics
        .audio_packets_received
        .fetch_add(1, Ordering::Relaxed);

    if let Ok(samples) =
        ctx.audio_coupler
            .codec_mut()
            .decode_f32(Some(parsed.primary), pcm_scratch, false)
    {
        let _ = ctx
            .audio_coupler
            .jitter_sync_mut()
            .push_audio_frame(parsed.header.capture_ts_us, &pcm_scratch[..samples]);
    }
}

fn handle_inbound_cursor(ctx: &SessionIoTaskContext, payload: &[u8]) {
    if let Ok((hdr, rest)) = parse_cursor_update(payload) {
        ctx.ack_cursor_hash
            .store(hdr.cursor_hash, Ordering::Release);
        if !rest.is_empty() {
            if let Ok(def) = decode_cursor_shape_def_frame(rest) {
                let mut sub = ctx
                    .entry
                    .input_subsystem
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                let _ = sub.cursor_cache.insert_compressed(&def);
            }
        }
    }
}

fn handle_inbound_telemetry(
    ctx: &mut SessionIoTaskContext,
    payload: &[u8],
    now_us: u64,
    clock_sync: &mut ClockSyncTracker,
) {
    let Ok((pkt, _)) = parse_telemetry_packet(payload) else {
        return;
    };
    if pkt.msg_kind == TELEMETRY_MSG_CLOCK_SYNC_RESP || pkt.msg_kind == TELEMETRY_MSG_CLOCK_SYNC_REQ
    {
        let update = clock_sync.process_sync_packet(&pkt, now_us);
        let rtt_ms = (update.rtt_us as f32) / 1000.0;
        let decode_ms = (pkt.decode_p50_us as f32) / 1000.0;
        let pipeline_ms = (rtt_ms * 0.5) + decode_ms;
        ctx.entry.metrics.set_rtt_ms(rtt_ms);
        ctx.entry.metrics.set_pipeline_latency_ms(pipeline_ms);
        ctx.entry
            .metrics
            .telemetry_samples
            .fetch_add(1, Ordering::Relaxed);
    }
    if pkt.loss_rate_permille <= 1000 {
        let loss_pct = (pkt.loss_rate_permille as f32) / 10.0;
        ctx.entry.metrics.set_packet_loss_pct(loss_pct);
        let _ = ctx
            .audio_coupler
            .codec_mut()
            .update_loss_hint(pkt.loss_rate_permille);
        let _ = ctx.audio_uplink.update_loss_hint(pkt.loss_rate_permille);
    }
}

fn bind_client_mux(peer_addr: SocketAddr, prefer_stepping: bool) -> Result<SinglePortMux, FfiError> {
    let bind_ip = match peer_addr.ip() {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };

    if prefer_stepping && peer_addr.is_ipv4() {
        if let Ok(mux) = SinglePortMux::bind_stepping(
            bind_ip,
            DEFAULT_MEDIA_UDP_PORT,
            MAX_MEDIA_UDP_PORT,
            DscpClass::Af41,
        ) {
            return Ok(mux);
        }
    }

    SinglePortMux::bind_explicit(SocketAddr::new(bind_ip, 0), DscpClass::Af41)
        .map_err(|e| FfiError::ConnectFailed(format!("UDP socket bind failed: {e}")))
}

#[allow(clippy::too_many_arguments)]
async fn establish_noise_handshake(
    mux: &SinglePortMux,
    peer_addr: SocketAddr,
    local_keypair: &LocalDeviceKeypair,
    peer_x25519_public: &[u8; 32],
    mut spake2_pairer: Option<Spake2Pairer>,
    spake2_start_msg: Option<&[u8]>,
    handshake_timeout_ms: u64,
    session_id_hint: u64,
) -> Result<(u32, ZbAeadCipher, ZbAeadCipher, bool), FfiError> {
    if handshake_timeout_ms == 0 {
        return Err(FfiError::ConnectFailed(
            "Noise_IK handshake timeout must be > 0 ms".to_string(),
        ));
    }

    let suite = preferred_cipher_suite();
    let mut noise = NoiseIkSession::new_initiator(local_keypair, peer_x25519_public, suite)
        .map_err(|e| FfiError::ConnectFailed(format!("Noise_IK initiator failed: {e}")))?;

    let payload_bytes = spake2_start_msg.unwrap_or(&[]);
    let mut wire_buf = [0u8; 1024];
    let outer_len = core::mem::size_of::<OuterHeader>();
    let noise_len = noise
        .write_message(payload_bytes, &mut wire_buf[outer_len..])
        .map_err(|e| FfiError::ConnectFailed(format!("Noise_IK msg1 write failed: {e}")))?;

    let outer = OuterHeader {
        channel_type: ChannelId::Handshake as u8,
        flags: OuterFlags::URGENT.bits(),
        hdr_ext: 0,
        session_id: (session_id_hint as u32).max(1),
        packet_seq: 1,
    };
    write_outer_header(&outer, &mut wire_buf[..outer_len])
        .map_err(|e| FfiError::ConnectFailed(format!("handshake header write failed: {e}")))?;

    mux.send_raw(&wire_buf[..outer_len + noise_len], peer_addr)
        .await
        .map_err(|e| FfiError::ConnectFailed(format!("Noise_IK msg1 send failed: {e}")))?;

    // Loop until deadline, skipping stray datagrams from unrelated sources or non-Handshake
    // channels, and fail closed on timeout or cryptographic authentication failure.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(handshake_timeout_ms);
    let mut recv_buf = [0u8; 1024];
    let mut resp_payload = [0u8; 512];

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(FfiError::ConnectFailed(format!(
                "Noise_IK handshake timed out after {handshake_timeout_ms} ms"
            )));
        }
        let remaining = deadline.saturating_duration_since(now);
        let recv_res = tokio::time::timeout(remaining, mux.socket().recv_from(&mut recv_buf)).await;

        let (n, src) = match recv_res {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                return Err(FfiError::ConnectFailed(format!(
                    "Noise_IK handshake recv I/O error: {err}"
                )));
            }
            Err(_) => {
                return Err(FfiError::ConnectFailed(format!(
                    "Noise_IK handshake timed out after {handshake_timeout_ms} ms"
                )));
            }
        };

        if src != peer_addr {
            continue;
        }
        let Ok((resp_outer, body)) = parse_outer_header(&recv_buf[..n]) else {
            continue;
        };
        if resp_outer.channel_type != ChannelId::Handshake as u8 {
            continue;
        }

        let resp_payload_len = noise.read_message(body, &mut resp_payload).map_err(|e| {
            FfiError::ConnectFailed(format!("Noise_IK msg2 authentication failed: {e}"))
        })?;
        if !noise.is_handshake_finished() {
            return Err(FfiError::ConnectFailed(
                "Noise_IK handshake did not complete after msg2".to_string(),
            ));
        }

        // Complete bidirectional SPAKE2 6-digit PIN verification when `pin_code` was supplied.
        if let Some(mut pairer) = spake2_pairer.take() {
            let client_confirm = pairer
                .process_peer_message(&resp_payload[..resp_payload_len])
                .map_err(|e| {
                    FfiError::ConnectFailed(format!("SPAKE2 PIN verification failed: {e}"))
                })?;
            let _spake_shared_key = pairer.finalize_shared_key().map_err(|e| {
                FfiError::ConnectFailed(format!("SPAKE2 key confirmation failed: {e}"))
            })?;

            if !client_confirm.is_empty() && outer_len + client_confirm.len() <= wire_buf.len() {
                let confirm_outer = OuterHeader {
                    channel_type: ChannelId::Handshake as u8,
                    flags: OuterFlags::URGENT.bits(),
                    hdr_ext: 1,
                    session_id: (session_id_hint as u32).max(1),
                    packet_seq: 2,
                };
                write_outer_header(&confirm_outer, &mut wire_buf[..outer_len]).map_err(|e| {
                    FfiError::ConnectFailed(format!("SPAKE2 confirm header write failed: {e}"))
                })?;
                wire_buf[outer_len..outer_len + client_confirm.len()]
                    .copy_from_slice(&client_confirm);
                let _ = mux
                    .send_raw(&wire_buf[..outer_len + client_confirm.len()], peer_addr)
                    .await;
            }
        }

        let keys = noise.into_transport_keys().map_err(|e| {
            FfiError::ConnectFailed(format!("Noise_IK transport key extraction failed: {e}"))
        })?;
        let (h2c, c2h) = keys
            .build_ciphers()
            .map_err(|e| FfiError::ConnectFailed(format!("Noise AEAD build failed: {e}")))?;
        return Ok((keys.session_id, c2h, h2c, true));
    }
}

fn negotiate_client_media_plan(
    host_caps: &PeerMediaCapabilities,
    client_caps: &PeerMediaCapabilities,
    config: &ZbStreamConfig,
    path_profile: PathProfile,
) -> Result<NegotiatedMediaPlan, FfiError> {
    let mut adj_host = *host_caps;
    let mut adj_client = *client_caps;

    match config.prefer_codec {
        ZbCodecType::Auto => {}
        ZbCodecType::H264 => {
            adj_host.hw_hevc = false;
            adj_host.hw_av1 = false;
            adj_host.hw_yuv444_hevc = false;
            adj_host.hw_yuv444_av1 = false;
            adj_client.hw_hevc = false;
            adj_client.hw_av1 = false;
            adj_client.hw_yuv444_hevc = false;
            adj_client.hw_yuv444_av1 = false;
        }
        ZbCodecType::Hevc => {
            adj_host.hw_av1 = false;
            adj_host.hw_yuv444_av1 = false;
            adj_client.hw_av1 = false;
            adj_client.hw_yuv444_av1 = false;
        }
        ZbCodecType::Av1 => {
            // Advertise AV1 if hardware supports it; CodecNegotiator safely falls back if not.
        }
    }

    let req = MediaNegotiationRequest {
        desired_width: config.width,
        desired_height: config.height,
        desired_fps: config.fps,
        profile_mode: if config.chroma_444 {
            EncodingProfileMode::OfficeTextSharp
        } else {
            EncodingProfileMode::LowLatencyGaming
        },
        path_profile,
        prefer_hdr_10bit: false,
    };

    let mut plan = CodecNegotiator::negotiate(&adj_host, &adj_client, &req)
        .map_err(|e| FfiError::ConnectFailed(format!("codec negotiation failed: {e}")))?;
    // Honor caller's validated target bitrate while keeping 0 B-frame and LTR policies intact.
    plan.encoder_config.bitrate_kbps = config.bitrate_kbps;
    plan.encoder_config.max_bitrate_kbps =
        config.bitrate_kbps.saturating_add(config.bitrate_kbps / 4);
    Ok(plan)
}

/// Validates stream parameters and resolves `target_addr` + `port` into a concrete `SocketAddr`.
pub fn validate_and_resolve_config(config: &ZbStreamConfig) -> Result<SocketAddr, FfiError> {
    validate_stream_config_params(config)?;

    let raw_target = config.target_addr.trim();
    if raw_target.is_empty() {
        return Err(FfiError::ConnectFailed(
            "target_addr must not be empty".to_string(),
        ));
    }

    if let Ok(sock) = raw_target.parse::<SocketAddr>() {
        if sock.port() == 0 {
            return Err(FfiError::ConnectFailed(
                "target port must be non-zero".to_string(),
            ));
        }
        return Ok(sock);
    }

    let ip: IpAddr = raw_target.parse().map_err(|_| {
        FfiError::ConnectFailed(format!("invalid target_addr IP/SocketAddr: '{raw_target}'"))
    })?;
    if config.port == 0 {
        return Err(FfiError::ConnectFailed(
            "target port must be non-zero".to_string(),
        ));
    }
    Ok(SocketAddr::new(ip, config.port))
}

fn validate_stream_config_params(config: &ZbStreamConfig) -> Result<(), FfiError> {
    if config.host_id.trim().is_empty() {
        return Err(FfiError::ConnectFailed(
            "host_id must not be empty".to_string(),
        ));
    }
    if config.width < 64 || config.width > MAX_ENCODER_WIDTH || !config.width.is_multiple_of(2) {
        return Err(FfiError::ConnectFailed(format!(
            "invalid width {} (must be even and in 64..={MAX_ENCODER_WIDTH})",
            config.width
        )));
    }
    if config.height < 64 || config.height > MAX_ENCODER_HEIGHT || !config.height.is_multiple_of(2)
    {
        return Err(FfiError::ConnectFailed(format!(
            "invalid height {} (must be even and in 64..={MAX_ENCODER_HEIGHT})",
            config.height
        )));
    }
    if config.fps == 0 || config.fps > MAX_ENCODER_FPS {
        return Err(FfiError::ConnectFailed(format!(
            "invalid fps {} (must be in 1..={MAX_ENCODER_FPS})",
            config.fps
        )));
    }
    if config.bitrate_kbps < 250 || config.bitrate_kbps > 300_000 {
        return Err(FfiError::ConnectFailed(format!(
            "invalid bitrate_kbps {} (must be in 250..=300000)",
            config.bitrate_kbps
        )));
    }
    Ok(())
}

/// Classifies an IP address into the appropriate ZeroBound `NetPathType`.
pub fn classify_net_path(ip: IpAddr) -> NetPathType {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_private() || v4.is_link_local() {
                NetPathType::LanDirect
            } else {
                NetPathType::WanStunConeP2p
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_private())
            {
                NetPathType::LanDirect
            } else if is_global_unicast_ipv6(v6) {
                NetPathType::WanIpv6Direct
            } else {
                NetPathType::WanStunConeP2p
            }
        }
    }
}

fn net_path_from_u8(raw: u8) -> NetPathType {
    match raw {
        0 => NetPathType::LanDirect,
        1 => NetPathType::WanIpv6Direct,
        2 => NetPathType::WanPortMapDirect,
        3 => NetPathType::WanStunConeP2p,
        4 => NetPathType::WanSymmetricP2p,
        _ => NetPathType::WanRelayFallback,
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
