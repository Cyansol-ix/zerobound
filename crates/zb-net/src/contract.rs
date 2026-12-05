use std::net::SocketAddr;
use thiserror::Error;
use zb_proto::{DeviceCode9, DeviceId, NetPathType, PathProfile};

pub const MAX_SYMMETRIC_SOCKETS: usize = 64;
pub const MAX_SYMMETRIC_TARGET_PORTS: usize = 256;
pub const MAX_SYMMETRIC_PROBE_BYTES: usize = 25_600;
pub const MAX_SYMMETRIC_DURATION_MS: u64 = 1200;
pub const SOCKET_RECV_SEND_BUF_BYTES: usize = 4 * 1024 * 1024;
pub const MDNS_FALLBACK_BROADCAST_DELAY_MS: u64 = 400;

#[derive(Debug, Error)]
pub enum NetError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("signaling error: {0}")]
    Signaling(String),
    #[error("connection waterfall timed out after {elapsed_ms} ms")]
    ConnectTimeout { elapsed_ms: u64 },
    #[error("symmetric punch budget exceeded")]
    PunchBudgetExceeded,
    #[error("zero-RTT migration rejected for session {0}")]
    MigrationRejected(u32),
    #[error("protocol error: {0}")]
    Proto(#[from] zb_proto::ProtoError),
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatBehaviorType {
    Unknown = 0,
    OpenInternet = 1,
    FullConeNat1 = 2,
    AddressRestrictedNat2 = 3,
    PortRestrictedNat3 = 4,
    SymmetricLinearDeltaNat4 = 5,
    SymmetricRandomNat4 = 6,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateKind {
    HostLan = 0,
    Ipv6Global = 1,
    PortMapped = 2,
    ServerReflexive = 3,
    Relay = 4,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetCandidate {
    pub candidate_id: u32,
    pub kind: CandidateKind,
    pub addr: SocketAddr,
    pub priority: u32,
}

#[derive(Debug, Clone)]
pub struct LocalEndpointProfile {
    pub device_id: DeviceId,
    pub device_code: Option<DeviceCode9>,
    pub ed25519_public: [u8; 32],
    pub nat_type: NatBehaviorType,
    pub nat_port_delta: i16,
    pub candidates: Vec<NetCandidate>,
}

#[derive(Debug, Clone)]
pub struct PeerCandidateBundle {
    pub peer_id: DeviceId,
    pub nat_type: NatBehaviorType,
    pub nat_port_delta: i16,
    pub candidates: Vec<NetCandidate>,
    pub punch_start_unix_ms: u64,
    pub punch_key: [u8; 32],
    pub session_token: u32,
    pub relay_addr: Option<SocketAddr>,
}

#[derive(Debug, Clone)]
pub struct NetworkPathEvent {
    pub session_id: u32,
    pub old_path: NetPathType,
    pub new_path: NetPathType,
    pub active_profile: PathProfile,
    pub peer_addr: SocketAddr,
    pub rtt_us: u32,
    pub is_zero_rtt_migration: bool,
}

#[async_trait::async_trait]
pub trait SignalingTransport: Send + Sync {
    async fn advertise_endpoint(&self, profile: &LocalEndpointProfile) -> Result<(), NetError>;
    async fn exchange_candidates(
        &self,
        peer_id: &DeviceId,
        local_candidates: &[NetCandidate],
    ) -> Result<PeerCandidateBundle, NetError>;
    async fn send_signaling_frame(&self, peer_id: &DeviceId, payload: &[u8]) -> Result<(), NetError>;
}

#[async_trait::async_trait]
pub trait DiscoveryService: Send + Sync {
    async fn scan_lan(&self, timeout_ms: u64) -> Result<Vec<LocalEndpointProfile>, NetError>;
    fn send_wol(&self, mac: [u8; 6], broadcast_addr: SocketAddr) -> Result<(), NetError>;
}

#[async_trait::async_trait]
pub trait WaterfallConnector: Send + Sync {
    async fn connect_waterfall(
        &self,
        bundle: &PeerCandidateBundle,
        local_port: u16,
    ) -> Result<(NetPathType, SocketAddr), NetError>;
}

pub trait PacketPacer: Send {
    fn on_packet_queued(&mut self, bytes: usize, now_us: u64);
    fn next_send_time_us(&self) -> u64;
    fn update_bandwidth_bps(&mut self, estimated_bps: u64);
}

pub trait AdaptiveFecCodec: Send {
    fn encode_parity(&mut self, data_shards: &[&[u8]], parity_out: &mut [&mut [u8]]) -> Result<(), NetError>;
    fn recover_missing(
        &mut self,
        shards: &mut [Option<&mut [u8]>],
        data_count: usize,
    ) -> Result<usize, NetError>;
}
