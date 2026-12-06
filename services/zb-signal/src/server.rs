use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, info, warn};
use zb_crypto::DeviceIdentity;
use zb_proto::{DeviceCode9, DeviceId, IPC_MAGIC, IPC_VERSION, ZbErrorCode};

use crate::punch::{PeerPunchContext, PunchCoordinator, PunchInvite};
use crate::registry::{
    AuthRateLimiter, DeviceRegistration, DeviceRegistry, EndpointCandidate,
    HEARTBEAT_INTERVAL_SECS, HeartbeatUpdate, MAX_ACCOUNT_ID_BYTES, MAX_CANDIDATES_PER_DEVICE,
    MAX_DEVICE_NAME_BYTES, MAX_FINGERPRINT_BYTES, NatType, OnlineDeviceRecord, PinFailureOutcome,
    RegistryError, current_unix_ms,
};
use crate::relay::{
    DEFAULT_RELAY_RATE_CAP_BYTES_PER_SEC, DEFAULT_RELAY_TTL_SECS, MicroRelayServer, RelayError,
    RelayPeers, RelayTable,
};
use crate::stun::DualPortStunServer;

/// Exact wire size of the standby binary heartbeat frame (AGENTS.md §1.3.2).
pub const BINARY_HEARTBEAT_FRAME_LEN: usize = 16;
pub const BINARY_HB_KIND_PING: u8 = 0x01;
pub const BINARY_HB_KIND_PONG: u8 = 0x02;

/// Binary WebSocket signaling wire constants shared with `zb-net::StandbySignalClient`.
pub const SIGNAL_BIN_MAGIC: u16 = 0x5A53; // "ZS"
pub const SIGNAL_BIN_VERSION: u8 = 0x01;
pub const WS_OP_ACK: u8 = 0x14;
pub const WS_OP_RELEASE_RELAY: u8 = 0x15;
pub const WS_OP_ERR: u8 = 0x1F;
pub const WS_RELEASE_RELAY_FRAME_LEN: usize = 26;

/// Hard WebSocket frame and message cap (64 KiB) to prevent OOM from untrusted peers.
pub const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_WS_FRAME_BYTES: usize = 64 * 1024;

const PEER_OUTBOUND_QUEUE_CAP: usize = 64;
const EVICTION_SWEEP_INTERVAL_SECS: u64 = 5;

/// Runtime configuration for `SignalServer`.
#[derive(Debug, Clone)]
pub struct SignalServerConfig {
    pub ws_bind: SocketAddr,
    pub stun_bind_a: SocketAddr,
    pub stun_bind_b: SocketAddr,
    pub relay_bind: SocketAddr,
    pub relay_ttl_secs: u64,
    pub relay_rate_cap_bytes_per_sec: u64,
}

impl SignalServerConfig {
    /// Ephemeral loopback config used by integration tests.
    #[allow(dead_code)]
    pub fn loopback_ephemeral() -> Self {
        let lo = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);
        Self {
            ws_bind: lo,
            stun_bind_a: lo,
            stun_bind_b: lo,
            relay_bind: lo,
            relay_ttl_secs: DEFAULT_RELAY_TTL_SECS,
            relay_rate_cap_bytes_per_sec: DEFAULT_RELAY_RATE_CAP_BYTES_PER_SEC,
        }
    }
}

/// Client -> `zb-signal` WebSocket JSON control messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientSignalMessage {
    Register {
        device_id: [u8; 16],
        account_id: Option<String>,
        device_name: String,
        ed25519_public: [u8; 32],
        x25519_public: [u8; 32],
        nat_type: NatType,
        port_delta: Option<i16>,
        candidates: Vec<EndpointCandidate>,
        measured_rtt_ms: u32,
        preferred_code: Option<u32>,
    },
    Heartbeat {
        device_code: u32,
        nat_type: Option<NatType>,
        port_delta: Option<Option<i16>>,
        candidates: Option<Vec<EndpointCandidate>>,
        measured_rtt_ms: Option<u32>,
    },
    LookupByCode {
        target_code: u32,
    },
    ListAccountDevices {
        account_id: String,
    },
    VerifyPinAttempt {
        device_fingerprint: String,
        pin_valid: bool,
        #[serde(default)]
        client_ip: Option<IpAddr>,
    },
    RequestPunch {
        target_code: u32,
        local_candidates: Vec<EndpointCandidate>,
        local_nat_type: NatType,
        local_port_delta: Option<i16>,
        local_rtt_ms: u32,
    },
    RequestRelay {
        target_code: u32,
        session_id: u32,
        local_udp_addr: Option<SocketAddr>,
    },
    RefreshRelay {
        session_id: u32,
    },
    ReleaseRelay {
        session_id: u32,
    },
    /// Emitted when a Tier 5 Relay session completes a 0-RTT background silent upgrade back to
    /// direct P2P (`new_path_tier` = `NetPathType as u8`), immediately reclaiming the old Relay
    /// forwarding binding and notifying the counterpart peer without ever touching media keys.
    RelayUpgradedToP2p {
        session_id: u32,
        new_path_tier: u8,
    },
}

/// `zb-signal` -> Client WebSocket JSON control messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerSignalMessage {
    Registered {
        device_code: u32,
        server_time_ms: u64,
        heartbeat_interval_secs: u64,
    },
    HeartbeatAck {
        server_time_ms: u64,
    },
    PeerInfo {
        record: OnlineDeviceRecord,
    },
    AccountDevices {
        devices: Vec<OnlineDeviceRecord>,
    },
    PinCheckResult {
        allowed: bool,
        remaining_attempts: Option<u8>,
        cooldown_secs: Option<u64>,
    },
    PunchInvite {
        invite: Box<PunchInvite>,
    },
    RelayAllocated {
        session_id: u32,
        relay_addr: SocketAddr,
        role: u8,
        bind_token: [u8; 16],
        expires_at_ms: u64,
        max_bytes_per_sec: u64,
    },
    RelayRefreshed {
        session_id: u32,
        expires_at_ms: u64,
    },
    RelayReleased {
        session_id: u32,
        released: bool,
    },
    RelayUpgradedNotice {
        session_id: u32,
        new_path_tier: u8,
        released: bool,
    },
    Error {
        code: u32,
        message: String,
    },
}

#[derive(Debug, Clone)]
enum OutboundFrame {
    Json(Box<ServerSignalMessage>),
    Binary4([u8; 4]),
    Binary16([u8; BINARY_HEARTBEAT_FRAME_LEN]),
}

#[inline]
fn encode_ws_bin_status(op: u8) -> [u8; 4] {
    let m = SIGNAL_BIN_MAGIC.to_le_bytes();
    [m[0], m[1], SIGNAL_BIN_VERSION, op]
}

/// Encodes a 16-byte compact binary standby heartbeat frame (Ping or Pong).
pub fn encode_binary_heartbeat(
    kind: u8,
    device_code: DeviceCode9,
    timestamp_ms: u64,
) -> [u8; BINARY_HEARTBEAT_FRAME_LEN] {
    let mut out = [0u8; BINARY_HEARTBEAT_FRAME_LEN];
    out[0..2].copy_from_slice(&IPC_MAGIC.to_le_bytes());
    out[2] = IPC_VERSION;
    out[3] = kind;
    out[4..8].copy_from_slice(&device_code.0.to_le_bytes());
    out[8..16].copy_from_slice(&timestamp_ms.to_le_bytes());
    out
}

/// Parses a 16-byte compact binary standby heartbeat frame.
pub fn parse_binary_heartbeat(buf: &[u8]) -> Option<(u8, DeviceCode9, u64)> {
    if buf.len() != BINARY_HEARTBEAT_FRAME_LEN {
        return None;
    }
    let magic = u16::from_le_bytes([buf[0], buf[1]]);
    if magic != IPC_MAGIC || buf[2] != IPC_VERSION {
        return None;
    }
    let kind = buf[3];
    let code = DeviceCode9(u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]));
    let ts_ms = u64::from_le_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);
    Some((kind, code, ts_ms))
}

struct SharedState {
    registry: Arc<DeviceRegistry>,
    rate_limiter: Arc<AuthRateLimiter>,
    punch: Arc<PunchCoordinator>,
    relay_table: Arc<RelayTable>,
    relay_addr: SocketAddr,
    relay_ttl_secs: u64,
    relay_rate_cap_bytes_per_sec: u64,
    peer_channels: DashMap<DeviceId, mpsc::Sender<OutboundFrame>>,
}

/// Running `zb-signal` instance hosting WebSocket signaling, dual-port RFC 5780 STUN,
/// and the Tier 5 zero-decrypt UDP micro-relay.
pub struct RunningSignalServer {
    ws_addr: SocketAddr,
    stun_addr_a: SocketAddr,
    stun_addr_b: SocketAddr,
    relay_addr: SocketAddr,
    registry: Arc<DeviceRegistry>,
    punch: Arc<PunchCoordinator>,
    relay_table: Arc<RelayTable>,
    stun_metrics: Arc<crate::stun::StunMetrics>,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningSignalServer {
    pub fn ws_addr(&self) -> SocketAddr {
        self.ws_addr
    }

    pub fn stun_addrs(&self) -> (SocketAddr, SocketAddr) {
        (self.stun_addr_a, self.stun_addr_b)
    }

    pub fn relay_addr(&self) -> SocketAddr {
        self.relay_addr
    }

    #[allow(dead_code)]
    pub fn relay_table(&self) -> Arc<RelayTable> {
        Arc::clone(&self.relay_table)
    }

    /// Triggers graceful shutdown across WebSocket, STUN, micro-relay, and eviction tasks.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
        let relay_metrics = self.relay_table.metrics();
        info!(
            online_devices = self.registry.online_count(),
            active_punch_txs = self.punch.active_transaction_count(),
            active_relay_sessions = self.relay_table.active_session_count(),
            stun_requests = self
                .stun_metrics
                .requests_handled
                .load(std::sync::atomic::Ordering::Relaxed),
            relay_packets_forwarded = relay_metrics
                .packets_forwarded
                .load(std::sync::atomic::Ordering::Relaxed),
            "zb-signal stopped cleanly"
        );
    }
}

/// Starts all `zb-signal` services concurrently on the current Tokio runtime.
pub async fn start_signal_server(config: SignalServerConfig) -> anyhow::Result<RunningSignalServer> {
    let ws_listener = TcpListener::bind(config.ws_bind).await?;
    let ws_addr = ws_listener.local_addr()?;

    let stun_server = DualPortStunServer::bind(config.stun_bind_a, config.stun_bind_b)?;
    let stun_addr_a = stun_server.addr_a();
    let stun_addr_b = stun_server.addr_b();
    let stun_metrics = stun_server.metrics();

    let relay_table = Arc::new(RelayTable::new());
    let relay_server = MicroRelayServer::bind(config.relay_bind, Arc::clone(&relay_table))?;
    let relay_addr = relay_server.local_addr();

    let registry = Arc::new(DeviceRegistry::new());
    let rate_limiter = Arc::new(AuthRateLimiter::default());
    let punch = Arc::new(PunchCoordinator::new());

    let shared = Arc::new(SharedState {
        registry: Arc::clone(&registry),
        rate_limiter: Arc::clone(&rate_limiter),
        punch: Arc::clone(&punch),
        relay_table: Arc::clone(&relay_table),
        relay_addr,
        relay_ttl_secs: config.relay_ttl_secs,
        relay_rate_cap_bytes_per_sec: config.relay_rate_cap_bytes_per_sec,
        peer_channels: DashMap::new(),
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let stun_task = tokio::spawn(stun_server.run(shutdown_rx.clone()));
    let relay_task = tokio::spawn(relay_server.run(shutdown_rx.clone()));
    let sweep_task = tokio::spawn(run_eviction_sweep(
        Arc::clone(&shared),
        shutdown_rx.clone(),
    ));
    let ws_task = tokio::spawn(run_ws_accept_loop(
        ws_listener,
        Arc::clone(&shared),
        shutdown_rx,
    ));

    info!(
        %ws_addr,
        %stun_addr_a,
        %stun_addr_b,
        %relay_addr,
        "zb-signal coordinator started"
    );

    Ok(RunningSignalServer {
        ws_addr,
        stun_addr_a,
        stun_addr_b,
        relay_addr,
        registry,
        punch,
        relay_table,
        stun_metrics,
        shutdown_tx,
        tasks: vec![ws_task, stun_task, relay_task, sweep_task],
    })
}

async fn run_eviction_sweep(state: Arc<SharedState>, mut shutdown: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(EVICTION_SWEEP_INTERVAL_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                let now_ms = current_unix_ms();
                let evicted_devices = state.registry.evict_stale(now_ms);
                for id in &evicted_devices {
                    state.peer_channels.remove(id);
                }
                let evicted_rate_limits = state.rate_limiter.evict_stale(now_ms);
                let evicted_punches = state.punch.evict_expired(now_ms);
                let evicted_relays = state.relay_table.evict_expired(now_ms);
                if !evicted_devices.is_empty()
                    || evicted_rate_limits > 0
                    || evicted_punches > 0
                    || evicted_relays > 0
                {
                    debug!(
                        devices = evicted_devices.len(),
                        rate_limits = evicted_rate_limits,
                        punches = evicted_punches,
                        relays = evicted_relays,
                        "swept stale entries"
                    );
                }
            }
        }
    }
}

async fn run_ws_accept_loop(
    listener: TcpListener,
    state: Arc<SharedState>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let st = Arc::clone(&state);
                        let sd = shutdown.clone();
                        tokio::spawn(async move {
                            if let Err(err) = handle_ws_connection(stream, peer_addr, st, sd).await {
                                debug!(%peer_addr, error = %err, "ws connection closed");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "ws accept error");
                    }
                }
            }
        }
    }
}

async fn handle_ws_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    state: Arc<SharedState>,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let _ = stream.set_nodelay(true);
    let ws_config = WebSocketConfig {
        max_message_size: Some(MAX_WS_MESSAGE_BYTES),
        max_frame_size: Some(MAX_WS_FRAME_BYTES),
        ..Default::default()
    };
    let ws_stream = tokio_tungstenite::accept_async_with_config(stream, Some(ws_config)).await?;
    let (mut ws_sink, mut ws_rx) = ws_stream.split();

    let (tx, mut rx) = mpsc::channel::<OutboundFrame>(PEER_OUTBOUND_QUEUE_CAP);
    let mut registered_device_id: Option<DeviceId> = None;

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            let msg = match frame {
                OutboundFrame::Json(payload) => match serde_json::to_string(&*payload) {
                    Ok(s) => Message::Text(s),
                    Err(_) => continue,
                },
                OutboundFrame::Binary4(bytes) => Message::Binary(bytes.to_vec()),
                OutboundFrame::Binary16(bytes) => Message::Binary(bytes.to_vec()),
            };
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
        let _ = ws_sink.close().await;
    });

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            maybe_msg = ws_rx.next() => {
                let Some(msg_res) = maybe_msg else {
                    break;
                };
                match msg_res {
                    Ok(Message::Binary(data)) => {
                        handle_binary_frame(&data, &state, &tx, registered_device_id).await;
                    }
                    Ok(Message::Text(text)) => {
                        handle_text_frame(
                            &text,
                            peer_addr.ip(),
                            &state,
                            &tx,
                            &mut registered_device_id,
                        ).await;
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                    Err(err) => {
                        debug!(%peer_addr, error = %err, "ws read error");
                        break;
                    }
                }
            }
        }
    }

    if let Some(dev_id) = registered_device_id {
        state
            .peer_channels
            .remove_if(&dev_id, |_, ch| ch.same_channel(&tx));
    }
    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

async fn handle_binary_frame(
    data: &[u8],
    state: &SharedState,
    tx: &mpsc::Sender<OutboundFrame>,
    registered_device_id: Option<DeviceId>,
) {
    // 1. Authenticated 26-byte binary `WS_OP_RELEASE_RELAY` frame from `zb-net::StandbySignalClient`:
    //    `magic(2B=0x5A53) || ver(1B=1) || op(1B=0x15) || session_id(4B) || role(1B) || new_path_tier(1B) || bind_token(16B)`.
    if data.len() >= 4
        && u16::from_le_bytes([data[0], data[1]]) == SIGNAL_BIN_MAGIC
        && data[2] == SIGNAL_BIN_VERSION
        && data[3] == WS_OP_RELEASE_RELAY
    {
        if data.len() != WS_RELEASE_RELAY_FRAME_LEN {
            let _ = tx.try_send(OutboundFrame::Binary4(encode_ws_bin_status(WS_OP_ERR)));
            return;
        }
        let session_id = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let role = data[8];
        let new_path_tier = data[9];
        let mut bind_token = [0u8; 16];
        bind_token.copy_from_slice(&data[10..26]);

        match state
            .relay_table
            .remove_by_bind_token_with_info(session_id, role, &bind_token)
        {
            Ok(Some(info)) => {
                debug!(
                    session_id,
                    role,
                    new_path_tier,
                    packets_forwarded = info.packets_forwarded,
                    bytes_forwarded = info.bytes_forwarded,
                    "reclaimed Tier 5 relay binding via authenticated binary WS_OP_RELEASE_RELAY"
                );
                if let Some(peer_id) = info.counterpart_for_role(role) {
                    if let Some(peer_tx) = state.peer_channels.get(&peer_id) {
                        let _ = peer_tx.try_send(OutboundFrame::Json(Box::new(
                            ServerSignalMessage::RelayUpgradedNotice {
                                session_id,
                                new_path_tier,
                                released: true,
                            },
                        )));
                    }
                }
                let _ = tx.try_send(OutboundFrame::Binary4(encode_ws_bin_status(WS_OP_ACK)));
            }
            Ok(None) | Err(_) => {
                let _ = tx.try_send(OutboundFrame::Binary4(encode_ws_bin_status(WS_OP_ERR)));
            }
        }
        return;
    }

    // 2. Authenticated 16-byte standby binary heartbeat ping (`0x5A42`).
    let Some(owner_id) = registered_device_id else {
        return;
    };
    let Some((kind, code, _client_ts)) = parse_binary_heartbeat(data) else {
        return;
    };
    if kind != BINARY_HB_KIND_PING {
        return;
    }
    // Verify the authenticated socket owns this 9-digit device code.
    let owns_code = state
        .registry
        .lookup_by_id(&owner_id)
        .is_some_and(|rec| rec.device_code == code.0);
    if !owns_code {
        return;
    }
    let now_ms = current_unix_ms();
    if state.registry.heartbeat_by_code_at(code, now_ms).is_ok() {
        let pong = encode_binary_heartbeat(BINARY_HB_KIND_PONG, code, now_ms);
        let _ = tx.try_send(OutboundFrame::Binary16(pong));
    }
}

async fn handle_text_frame(
    text: &str,
    peer_ip: IpAddr,
    state: &SharedState,
    tx: &mpsc::Sender<OutboundFrame>,
    registered_device_id: &mut Option<DeviceId>,
) {
    let msg: ClientSignalMessage = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(err) => {
            send_error(
                tx,
                ZbErrorCode::InvalidPacket as u32,
                format!("malformed signaling json: {err}"),
            );
            return;
        }
    };

    match msg {
        ClientSignalMessage::Register {
            device_id,
            account_id,
            device_name,
            ed25519_public,
            x25519_public,
            nat_type,
            port_delta,
            candidates,
            measured_rtt_ms,
            preferred_code,
        } => {
            if device_name.len() > MAX_DEVICE_NAME_BYTES {
                send_error(
                    tx,
                    ZbErrorCode::PayloadTooLarge as u32,
                    format!("device_name exceeds {MAX_DEVICE_NAME_BYTES} bytes"),
                );
                return;
            }
            if let Some(ref acct) = account_id {
                if acct.len() > MAX_ACCOUNT_ID_BYTES {
                    send_error(
                        tx,
                        ZbErrorCode::PayloadTooLarge as u32,
                        format!("account_id exceeds {MAX_ACCOUNT_ID_BYTES} bytes"),
                    );
                    return;
                }
            }
            if candidates.len() > MAX_CANDIDATES_PER_DEVICE {
                send_error(
                    tx,
                    ZbErrorCode::PayloadTooLarge as u32,
                    format!("candidates exceed limit of {MAX_CANDIDATES_PER_DEVICE}"),
                );
                return;
            }

            let dev_id = DeviceId(device_id);
            let req = DeviceRegistration {
                identity: DeviceIdentity {
                    device_id: dev_id,
                    ed25519_public,
                    x25519_public,
                },
                account_id,
                device_name,
                nat_type,
                port_delta,
                candidates,
                measured_rtt_ms,
                preferred_code: preferred_code.map(DeviceCode9),
            };
            let now_ms = current_unix_ms();
            match state.registry.register_at(req, now_ms) {
                Ok(rec) => {
                    if let Some(prev_id) = *registered_device_id {
                        if prev_id != dev_id {
                            state
                                .peer_channels
                                .remove_if(&prev_id, |_, ch| ch.same_channel(tx));
                        }
                    }
                    *registered_device_id = Some(dev_id);
                    state.peer_channels.insert(dev_id, tx.clone());
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::Registered {
                            device_code: rec.device_code,
                            server_time_ms: now_ms,
                            heartbeat_interval_secs: HEARTBEAT_INTERVAL_SECS,
                        },
                    )));
                }
                Err(err @ RegistryError::InputTooLarge { .. }) => {
                    send_error(tx, ZbErrorCode::PayloadTooLarge as u32, err.to_string());
                }
                Err(err) => {
                    send_error(tx, ZbErrorCode::InvalidPacket as u32, err.to_string());
                }
            }
        }
        ClientSignalMessage::Heartbeat {
            device_code,
            nat_type,
            port_delta,
            candidates,
            measured_rtt_ms,
        } => {
            // Require authenticated registered WS session; never allow unregistered
            // callers to mutate another device's candidates or NAT metadata by code.
            let Some(dev_id) = *registered_device_id else {
                send_error(
                    tx,
                    ZbErrorCode::UntrustedPeer as u32,
                    "register before sending heartbeat".to_owned(),
                );
                return;
            };
            if let Some(ref cands) = candidates {
                if cands.len() > MAX_CANDIDATES_PER_DEVICE {
                    send_error(
                        tx,
                        ZbErrorCode::PayloadTooLarge as u32,
                        format!("candidates exceed limit of {MAX_CANDIDATES_PER_DEVICE}"),
                    );
                    return;
                }
            }
            let Some(existing) = state.registry.lookup_by_id(&dev_id) else {
                send_error(
                    tx,
                    ZbErrorCode::DeviceLost as u32,
                    "device registration expired".to_owned(),
                );
                return;
            };
            if existing.device_code != device_code {
                send_error(
                    tx,
                    ZbErrorCode::PermissionDenied as u32,
                    "heartbeat device_code does not match authenticated session".to_owned(),
                );
                return;
            }
            let now_ms = current_unix_ms();
            let update = HeartbeatUpdate {
                nat_type,
                port_delta,
                candidates,
                measured_rtt_ms,
            };
            match state.registry.heartbeat_by_id_at(&dev_id, update, now_ms) {
                Ok(_) => {
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::HeartbeatAck {
                            server_time_ms: now_ms,
                        },
                    )));
                }
                Err(err @ RegistryError::InputTooLarge { .. }) => {
                    send_error(tx, ZbErrorCode::PayloadTooLarge as u32, err.to_string());
                }
                Err(err) => {
                    send_error(tx, ZbErrorCode::DeviceLost as u32, err.to_string());
                }
            }
        }
        ClientSignalMessage::LookupByCode { target_code } => {
            let now_ms = current_unix_ms();
            let lookup_fp = match *registered_device_id {
                Some(dev_id) => format!("lookup:{}", device_id_hex(dev_id)),
                None => format!("lookup:{peer_ip}"),
            };
            if let Err(zb_crypto::CryptoError::RateLimited { cooldown_secs }) =
                state.rate_limiter.check_allowed(peer_ip, &lookup_fp, now_ms)
            {
                send_error(
                    tx,
                    ZbErrorCode::RateLimited as u32,
                    format!("lookup rate limited; retry after {cooldown_secs}s"),
                );
                return;
            }
            match state.registry.lookup_by_code(DeviceCode9(target_code)) {
                Some(record) => {
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::PeerInfo { record },
                    )));
                }
                None => {
                    send_error(
                        tx,
                        ZbErrorCode::DeviceLost as u32,
                        format!("device code {target_code} offline or not found"),
                    );
                }
            }
        }
        ClientSignalMessage::ListAccountDevices { account_id } => {
            if account_id.len() > MAX_ACCOUNT_ID_BYTES {
                send_error(
                    tx,
                    ZbErrorCode::PayloadTooLarge as u32,
                    format!("account_id exceeds {MAX_ACCOUNT_ID_BYTES} bytes"),
                );
                return;
            }
            let devices = state.registry.list_by_account(&account_id);
            let _ = tx.try_send(OutboundFrame::Json(Box::new(
                ServerSignalMessage::AccountDevices { devices },
            )));
        }
        ClientSignalMessage::VerifyPinAttempt {
            device_fingerprint,
            pin_valid,
            client_ip,
        } => {
            // Only an authenticated registered host may report PIN verification outcomes.
            let Some(reporter_id) = *registered_device_id else {
                send_error(
                    tx,
                    ZbErrorCode::UntrustedPeer as u32,
                    "register before reporting pin verification".to_owned(),
                );
                return;
            };
            if device_fingerprint.is_empty() || device_fingerprint.len() > MAX_FINGERPRINT_BYTES {
                send_error(
                    tx,
                    ZbErrorCode::PayloadTooLarge as u32,
                    format!("device_fingerprint must be 1..={MAX_FINGERPRINT_BYTES} bytes"),
                );
                return;
            }

            let now_ms = current_unix_ms();
            if pin_valid {
                // Prevent brute-force lockout bypass: never allow a caller to reset its own
                // source-IP or own device-ID lockout, nor reset while locked itself.
                let reporter_fp = device_id_hex(reporter_id);
                let Some(reported_client_ip) = client_ip else {
                    send_error(
                        tx,
                        ZbErrorCode::PermissionDenied as u32,
                        "cannot self-reset pin lockout without distinct remote client_ip"
                            .to_owned(),
                    );
                    return;
                };
                if reported_client_ip == peer_ip
                    || device_fingerprint == reporter_fp
                    || state
                        .rate_limiter
                        .remaining_lockout_secs(peer_ip, &device_fingerprint, now_ms)
                        .is_some()
                {
                    send_error(
                        tx,
                        ZbErrorCode::PermissionDenied as u32,
                        "self-reset of pin brute-force lockout is forbidden".to_owned(),
                    );
                    return;
                }
                state
                    .rate_limiter
                    .record_pin_success(reported_client_ip, &device_fingerprint);
                let _ = tx.try_send(OutboundFrame::Json(Box::new(
                    ServerSignalMessage::PinCheckResult {
                        allowed: true,
                        remaining_attempts: None,
                        cooldown_secs: None,
                    },
                )));
            } else {
                let target_ip = client_ip.unwrap_or(peer_ip);
                if let Err(zb_crypto::CryptoError::RateLimited { cooldown_secs }) = state
                    .rate_limiter
                    .check_allowed(target_ip, &device_fingerprint, now_ms)
                {
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::PinCheckResult {
                            allowed: false,
                            remaining_attempts: Some(0),
                            cooldown_secs: Some(cooldown_secs),
                        },
                    )));
                    return;
                }
                match state.rate_limiter.record_pin_failure(
                    target_ip,
                    &device_fingerprint,
                    now_ms,
                ) {
                    PinFailureOutcome::AllowedRetry { remaining_attempts } => {
                        let _ = tx.try_send(OutboundFrame::Json(Box::new(
                            ServerSignalMessage::PinCheckResult {
                                allowed: false,
                                remaining_attempts: Some(remaining_attempts),
                                cooldown_secs: None,
                            },
                        )));
                    }
                    PinFailureOutcome::Locked { cooldown_secs } => {
                        let _ = tx.try_send(OutboundFrame::Json(Box::new(
                            ServerSignalMessage::PinCheckResult {
                                allowed: false,
                                remaining_attempts: Some(0),
                                cooldown_secs: Some(cooldown_secs),
                            },
                        )));
                    }
                }
            }
        }
        ClientSignalMessage::RequestPunch {
            target_code,
            local_candidates,
            local_nat_type,
            local_port_delta,
            local_rtt_ms,
        } => {
            if local_candidates.len() > MAX_CANDIDATES_PER_DEVICE {
                send_error(
                    tx,
                    ZbErrorCode::PayloadTooLarge as u32,
                    format!("local_candidates exceed limit of {MAX_CANDIDATES_PER_DEVICE}"),
                );
                return;
            }
            let Some(initiator_id) = *registered_device_id else {
                send_error(
                    tx,
                    ZbErrorCode::UntrustedPeer as u32,
                    "register before requesting punch".to_owned(),
                );
                return;
            };
            let Some(initiator_rec) = state.registry.lookup_by_id(&initiator_id) else {
                send_error(
                    tx,
                    ZbErrorCode::DeviceLost as u32,
                    "initiator registration expired".to_owned(),
                );
                return;
            };
            let Some(responder_rec) = state.registry.lookup_by_code(DeviceCode9(target_code)) else {
                send_error(
                    tx,
                    ZbErrorCode::DeviceLost as u32,
                    format!("target device {target_code} offline"),
                );
                return;
            };

            let initiator_ctx = PeerPunchContext {
                device_id: initiator_rec.device_id(),
                device_code: initiator_rec.device_code9(),
                nat_type: local_nat_type,
                port_delta: local_port_delta,
                candidates: if local_candidates.is_empty() {
                    initiator_rec.candidates
                } else {
                    local_candidates
                },
                measured_rtt_ms: local_rtt_ms,
            };
            let responder_ctx = PeerPunchContext::from(&responder_rec);
            let now_ms = current_unix_ms();

            match state
                .punch
                .coordinate(&initiator_ctx, &responder_ctx, now_ms)
            {
                Ok(coordinated) => {
                    debug!(
                        session_token = coordinated.invite_for_initiator.session_token,
                        estimated_skew_ms = coordinated.estimated_skew_ms,
                        tier = ?coordinated.invite_for_initiator.recommended_tier,
                        "dispatching synchronized P2P punch invites"
                    );
                    // Dispatch to responder first (often slightly higher hop), then initiator.
                    if let Some(peer_tx) = state.peer_channels.get(&responder_rec.device_id()) {
                        let _ = peer_tx.try_send(OutboundFrame::Json(Box::new(
                            ServerSignalMessage::PunchInvite {
                                invite: Box::new(coordinated.invite_for_responder),
                            },
                        )));
                    }
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::PunchInvite {
                            invite: Box::new(coordinated.invite_for_initiator),
                        },
                    )));
                }
                Err(err) => {
                    send_error(tx, ZbErrorCode::PunchBudgetExceeded as u32, err.to_string());
                }
            }
        }
        ClientSignalMessage::RequestRelay {
            target_code,
            session_id,
            local_udp_addr,
        } => {
            let Some(initiator_id) = *registered_device_id else {
                send_error(
                    tx,
                    ZbErrorCode::UntrustedPeer as u32,
                    "register before requesting relay".to_owned(),
                );
                return;
            };
            let Some(responder_rec) = state.registry.lookup_by_code(DeviceCode9(target_code)) else {
                send_error(
                    tx,
                    ZbErrorCode::DeviceLost as u32,
                    format!("target device {target_code} offline"),
                );
                return;
            };

            let now_ms = current_unix_ms();
            let peers = RelayPeers {
                owner_a: initiator_id,
                owner_b: responder_rec.device_id(),
                addr_a: local_udp_addr,
                addr_b: None,
            };
            match state.relay_table.allocate(
                session_id,
                peers,
                state.relay_ttl_secs,
                state.relay_rate_cap_bytes_per_sec,
                now_ms,
            ) {
                Ok(alloc) => {
                    if let Some(peer_tx) = state.peer_channels.get(&responder_rec.device_id()) {
                        let _ = peer_tx.try_send(OutboundFrame::Json(Box::new(
                            ServerSignalMessage::RelayAllocated {
                                session_id: alloc.session_id,
                                relay_addr: state.relay_addr,
                                role: 1,
                                bind_token: alloc.bind_token_b,
                                expires_at_ms: alloc.expires_at_ms,
                                max_bytes_per_sec: alloc.max_bytes_per_sec,
                            },
                        )));
                    }
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::RelayAllocated {
                            session_id: alloc.session_id,
                            relay_addr: state.relay_addr,
                            role: 0,
                            bind_token: alloc.bind_token_a,
                            expires_at_ms: alloc.expires_at_ms,
                            max_bytes_per_sec: alloc.max_bytes_per_sec,
                        },
                    )));
                }
                Err(err) => {
                    send_error(tx, ZbErrorCode::InvalidPacket as u32, err.to_string());
                }
            }
        }
        ClientSignalMessage::RefreshRelay { session_id } => {
            let Some(requester_id) = *registered_device_id else {
                send_error(
                    tx,
                    ZbErrorCode::UntrustedPeer as u32,
                    "register before refreshing relay".to_owned(),
                );
                return;
            };
            let now_ms = current_unix_ms();
            match state.relay_table.refresh_ttl(
                session_id,
                requester_id,
                state.relay_ttl_secs,
                now_ms,
            ) {
                Ok(expires_at_ms) => {
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::RelayRefreshed {
                            session_id,
                            expires_at_ms,
                        },
                    )));
                }
                Err(RelayError::Unauthorized) => {
                    send_error(
                        tx,
                        ZbErrorCode::PermissionDenied as u32,
                        RelayError::Unauthorized.to_string(),
                    );
                }
                Err(err) => {
                    send_error(tx, ZbErrorCode::DeviceLost as u32, err.to_string());
                }
            }
        }
        ClientSignalMessage::ReleaseRelay { session_id } => {
            let Some(requester_id) = *registered_device_id else {
                send_error(
                    tx,
                    ZbErrorCode::UntrustedPeer as u32,
                    "register before releasing relay".to_owned(),
                );
                return;
            };
            match state
                .relay_table
                .remove_by_owner_with_info(session_id, requester_id)
            {
                Ok(maybe_info) => {
                    let released = maybe_info.is_some();
                    if let Some(info) = maybe_info {
                        if let Some(peer_id) = info.counterpart_of(requester_id) {
                            if let Some(peer_tx) = state.peer_channels.get(&peer_id) {
                                let _ = peer_tx.try_send(OutboundFrame::Json(Box::new(
                                    ServerSignalMessage::RelayReleased {
                                        session_id,
                                        released: true,
                                    },
                                )));
                            }
                        }
                    }
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::RelayReleased {
                            session_id,
                            released,
                        },
                    )));
                }
                Err(RelayError::Unauthorized) => {
                    send_error(
                        tx,
                        ZbErrorCode::PermissionDenied as u32,
                        RelayError::Unauthorized.to_string(),
                    );
                }
                Err(err) => {
                    send_error(tx, ZbErrorCode::InvalidPacket as u32, err.to_string());
                }
            }
        }
        ClientSignalMessage::RelayUpgradedToP2p {
            session_id,
            new_path_tier,
        } => {
            let Some(requester_id) = *registered_device_id else {
                send_error(
                    tx,
                    ZbErrorCode::UntrustedPeer as u32,
                    "register before reporting relay upgrade".to_owned(),
                );
                return;
            };
            match state
                .relay_table
                .remove_by_owner_with_info(session_id, requester_id)
            {
                Ok(maybe_info) => {
                    let released = maybe_info.is_some();
                    if let Some(info) = maybe_info {
                        debug!(
                            session_id,
                            new_path_tier,
                            packets_forwarded = info.packets_forwarded,
                            bytes_forwarded = info.bytes_forwarded,
                            "reclaimed Tier 5 relay binding after 0-RTT P2P upgrade"
                        );
                        if let Some(peer_id) = info.counterpart_of(requester_id) {
                            if let Some(peer_tx) = state.peer_channels.get(&peer_id) {
                                let _ = peer_tx.try_send(OutboundFrame::Json(Box::new(
                                    ServerSignalMessage::RelayUpgradedNotice {
                                        session_id,
                                        new_path_tier,
                                        released: true,
                                    },
                                )));
                            }
                        }
                    }
                    let _ = tx.try_send(OutboundFrame::Json(Box::new(
                        ServerSignalMessage::RelayUpgradedNotice {
                            session_id,
                            new_path_tier,
                            released,
                        },
                    )));
                }
                Err(RelayError::Unauthorized) => {
                    send_error(
                        tx,
                        ZbErrorCode::PermissionDenied as u32,
                        RelayError::Unauthorized.to_string(),
                    );
                }
                Err(err) => {
                    send_error(tx, ZbErrorCode::InvalidPacket as u32, err.to_string());
                }
            }
        }
    }
}

fn device_id_hex(id: DeviceId) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for byte in id.0 {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

fn send_error(tx: &mpsc::Sender<OutboundFrame>, code: u32, message: String) {
    let _ = tx.try_send(OutboundFrame::Json(Box::new(ServerSignalMessage::Error {
        code,
        message,
    })));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::connect_async;

    async fn send_json<S>(ws: &mut S, msg: &ClientSignalMessage)
    where
        S: SinkExt<Message> + Unpin,
        S::Error: std::fmt::Debug,
    {
        let raw = serde_json::to_string(msg).expect("serialize client msg");
        ws.send(Message::Text(raw)).await.expect("send ws text");
    }

    async fn recv_json<S>(ws: &mut S) -> ServerSignalMessage
    where
        S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let item = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("ws recv timeout")
            .expect("ws stream open")
            .expect("ws frame ok");
        match item {
            Message::Text(text) => serde_json::from_str(&text).expect("parse server msg"),
            other => panic!("expected ws text message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ws_relay_upgrade_reclaims_binding_notifies_peer_and_blocks_intruder() {
        let server = start_signal_server(SignalServerConfig::loopback_ephemeral())
            .await
            .expect("start signal server");
        let url = format!("ws://{}/ws", server.ws_addr());

        let (mut ws_host, _) = connect_async(&url).await.expect("connect host");
        let (mut ws_client, _) = connect_async(&url).await.expect("connect client");
        let (mut ws_intruder, _) = connect_async(&url).await.expect("connect intruder");

        send_json(
            &mut ws_host,
            &ClientSignalMessage::Register {
                device_id: [0xA1; 16],
                account_id: None,
                device_name: "Host".to_owned(),
                ed25519_public: [0x11; 32],
                x25519_public: [0x12; 32],
                nat_type: NatType::Symmetric,
                port_delta: None,
                candidates: vec![],
                measured_rtt_ms: 15,
                preferred_code: Some(222_333_444),
            },
        )
        .await;
        let host_code = match recv_json(&mut ws_host).await {
            ServerSignalMessage::Registered { device_code, .. } => device_code,
            other => panic!("expected Registered for host, got {other:?}"),
        };

        send_json(
            &mut ws_client,
            &ClientSignalMessage::Register {
                device_id: [0xB2; 16],
                account_id: None,
                device_name: "Client".to_owned(),
                ed25519_public: [0x21; 32],
                x25519_public: [0x22; 32],
                nat_type: NatType::Symmetric,
                port_delta: None,
                candidates: vec![],
                measured_rtt_ms: 18,
                preferred_code: Some(555_666_777),
            },
        )
        .await;
        assert!(matches!(
            recv_json(&mut ws_client).await,
            ServerSignalMessage::Registered { .. }
        ));

        send_json(
            &mut ws_intruder,
            &ClientSignalMessage::Register {
                device_id: [0xCC; 16],
                account_id: None,
                device_name: "Intruder".to_owned(),
                ed25519_public: [0x31; 32],
                x25519_public: [0x32; 32],
                nat_type: NatType::FullCone,
                port_delta: None,
                candidates: vec![],
                measured_rtt_ms: 10,
                preferred_code: Some(888_999_111),
            },
        )
        .await;
        assert!(matches!(
            recv_json(&mut ws_intruder).await,
            ServerSignalMessage::Registered { .. }
        ));

        // Client allocates Tier 5 Relay binding.
        let sid = 0x0BAD_F00Du32;
        send_json(
            &mut ws_client,
            &ClientSignalMessage::RequestRelay {
                target_code: host_code,
                session_id: sid,
                local_udp_addr: None,
            },
        )
        .await;
        assert!(matches!(
            recv_json(&mut ws_client).await,
            ServerSignalMessage::RelayAllocated { session_id, .. } if session_id == sid
        ));
        assert!(matches!(
            recv_json(&mut ws_host).await,
            ServerSignalMessage::RelayAllocated { session_id, .. } if session_id == sid
        ));
        assert_eq!(server.relay_table().active_session_count(), 1);

        // Unauthorized third party attempting RelayUpgradedToP2p MUST be rejected.
        send_json(
            &mut ws_intruder,
            &ClientSignalMessage::RelayUpgradedToP2p {
                session_id: sid,
                new_path_tier: 3,
            },
        )
        .await;
        match recv_json(&mut ws_intruder).await {
            ServerSignalMessage::Error { code, .. } => {
                assert_eq!(code, ZbErrorCode::PermissionDenied as u32);
            }
            other => panic!("expected PermissionDenied error, got {other:?}"),
        }
        assert_eq!(server.relay_table().active_session_count(), 1);

        // Client upgrades 0-RTT to Tier 3 P2P and notifies zb-signal -> binding reclaimed & Host notified!
        send_json(
            &mut ws_client,
            &ClientSignalMessage::RelayUpgradedToP2p {
                session_id: sid,
                new_path_tier: 3,
            },
        )
        .await;
        match recv_json(&mut ws_client).await {
            ServerSignalMessage::RelayUpgradedNotice {
                session_id,
                new_path_tier,
                released,
            } => {
                assert_eq!(session_id, sid);
                assert_eq!(new_path_tier, 3);
                assert!(released);
            }
            other => panic!("expected RelayUpgradedNotice for client, got {other:?}"),
        }
        match recv_json(&mut ws_host).await {
            ServerSignalMessage::RelayUpgradedNotice {
                session_id,
                new_path_tier,
                released,
            } => {
                assert_eq!(session_id, sid);
                assert_eq!(new_path_tier, 3);
                assert!(released);
            }
            other => panic!("expected RelayUpgradedNotice pushed to host, got {other:?}"),
        }
        assert_eq!(server.relay_table().active_session_count(), 0);

        server.shutdown().await;
    }

    #[tokio::test]
    async fn ws_binary_release_relay_requires_valid_bind_token_and_notifies_peer() {
        let server = start_signal_server(SignalServerConfig::loopback_ephemeral())
            .await
            .expect("start signal server");
        let url = format!("ws://{}/ws", server.ws_addr());

        let (mut ws_host, _) = connect_async(&url).await.expect("connect host");
        let (mut ws_client, _) = connect_async(&url).await.expect("connect client");

        send_json(
            &mut ws_host,
            &ClientSignalMessage::Register {
                device_id: [0xD1; 16],
                account_id: None,
                device_name: "BinHost".to_owned(),
                ed25519_public: [0x41; 32],
                x25519_public: [0x42; 32],
                nat_type: NatType::Symmetric,
                port_delta: None,
                candidates: vec![],
                measured_rtt_ms: 12,
                preferred_code: Some(311_222_333),
            },
        )
        .await;
        let host_code = match recv_json(&mut ws_host).await {
            ServerSignalMessage::Registered { device_code, .. } => device_code,
            other => panic!("expected Registered for host, got {other:?}"),
        };

        send_json(
            &mut ws_client,
            &ClientSignalMessage::Register {
                device_id: [0xE2; 16],
                account_id: None,
                device_name: "BinClient".to_owned(),
                ed25519_public: [0x51; 32],
                x25519_public: [0x52; 32],
                nat_type: NatType::Symmetric,
                port_delta: None,
                candidates: vec![],
                measured_rtt_ms: 14,
                preferred_code: Some(411_555_666),
            },
        )
        .await;
        assert!(matches!(
            recv_json(&mut ws_client).await,
            ServerSignalMessage::Registered { .. }
        ));

        let sid = 0xABCD_1122u32;
        send_json(
            &mut ws_client,
            &ClientSignalMessage::RequestRelay {
                target_code: host_code,
                session_id: sid,
                local_udp_addr: None,
            },
        )
        .await;
        let client_bind_token = match recv_json(&mut ws_client).await {
            ServerSignalMessage::RelayAllocated {
                session_id,
                role,
                bind_token,
                ..
            } => {
                assert_eq!(session_id, sid);
                assert_eq!(role, 0);
                bind_token
            }
            other => panic!("expected RelayAllocated for client, got {other:?}"),
        };
        assert!(matches!(
            recv_json(&mut ws_host).await,
            ServerSignalMessage::RelayAllocated { session_id, role: 1, .. } if session_id == sid
        ));
        assert_eq!(server.relay_table().active_session_count(), 1);

        let build_bin_release = |token: &[u8; 16]| -> Vec<u8> {
            let mut f = [0u8; WS_RELEASE_RELAY_FRAME_LEN];
            f[0..2].copy_from_slice(&SIGNAL_BIN_MAGIC.to_le_bytes());
            f[2] = SIGNAL_BIN_VERSION;
            f[3] = WS_OP_RELEASE_RELAY;
            f[4..8].copy_from_slice(&sid.to_le_bytes());
            f[8] = 0; // role 0 (client)
            f[9] = 3; // Tier 3 WanStunConeP2p
            f[10..26].copy_from_slice(token);
            f.to_vec()
        };

        // 1. Negative test: on-demand binary WS with FORGED bind_token MUST receive WS_OP_ERR
        //    and MUST NOT release the Relay binding!
        let (mut ws_forged, _) = connect_async(&url).await.expect("connect forged");
        let mut wrong_token = client_bind_token;
        wrong_token[0] ^= 0xFF;
        ws_forged
            .send(Message::Binary(build_bin_release(&wrong_token)))
            .await
            .expect("send forged bin release");
        let forged_resp = tokio::time::timeout(Duration::from_secs(2), ws_forged.next())
            .await
            .expect("forged resp timeout")
            .expect("stream")
            .expect("msg");
        assert_eq!(
            forged_resp,
            Message::Binary(encode_ws_bin_status(WS_OP_ERR).to_vec()),
            "forged bind_token MUST be rejected with WS_OP_ERR"
        );
        assert_eq!(
            server.relay_table().active_session_count(),
            1,
            "forged WS_OP_RELEASE_RELAY MUST NOT release relay binding"
        );

        // 2. Positive test: authentic bind_token receives WS_OP_ACK, reclaims binding, and pushes
        //    RelayUpgradedNotice to Host!
        let (mut ws_release, _) = connect_async(&url).await.expect("connect release");
        ws_release
            .send(Message::Binary(build_bin_release(&client_bind_token)))
            .await
            .expect("send valid bin release");
        let ack_resp = tokio::time::timeout(Duration::from_secs(2), ws_release.next())
            .await
            .expect("ack timeout")
            .expect("stream")
            .expect("msg");
        assert_eq!(
            ack_resp,
            Message::Binary(encode_ws_bin_status(WS_OP_ACK).to_vec())
        );
        assert_eq!(server.relay_table().active_session_count(), 0);

        match recv_json(&mut ws_host).await {
            ServerSignalMessage::RelayUpgradedNotice {
                session_id,
                new_path_tier,
                released,
            } => {
                assert_eq!(session_id, sid);
                assert_eq!(new_path_tier, 3);
                assert!(released);
            }
            other => panic!("expected RelayUpgradedNotice pushed to host, got {other:?}"),
        }

        server.shutdown().await;
    }
}
