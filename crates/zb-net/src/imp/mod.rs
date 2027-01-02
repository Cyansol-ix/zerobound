//! `zb-net` implementation module:
//! - `discovery`: pure-Rust mDNS (`_zerobound._udp.local.`), UDP `47988` anti-reflection fallback,
//!   virtual interface filter, and Wake-on-LAN magic packet emitter.
//! - `mux`: single-port UDP `47990..=48010` 5-channel multiplexer integrated with `ArenaSlabPool`,
//!   in-place AEAD (`ZbAeadCipher`), and two-phase 128-bit `AntiReplayTracker`.
//! - `signal_client`: zero-allocation 8 KiB ring-buffered 16-byte standby heartbeat framing +
//!   active binary WebSocket candidate exchange (`tokio-tungstenite`).
//! - `clock_sync`: `0x05` PTP-lite RTT, lowest-3-of-10 offset filter, linear crystal drift slope,
//!   and OWD gradient estimator.
//! - `punch_cone`: Happy Eyeballs `Cost(path)` scoring and Tier 0 / Tier 3 synchronized `< 10 ms`
//!   bidirectional `0xF1` HMAC-BLAKE2s-128 authenticated punch handshake.
//! - `port_map`: event-driven Tier 2 PCP (RFC 6887), NAT-PMP (RFC 6886), and UPnP-IGD mapper
//!   with zero periodic standby SSDP scanning.
//! - `symmetric_punch`: Tier 4 linear port-delta prediction and controlled `64x256` birthday-paradox
//!   probing strictly capped at `< 25 KB` and `<= 1.2 s` with immediate socket cleanup.
//! - `waterfall`: full 6-tier `WaterfallConnector` (`LanDirect` .. `WanRelayFallback`) plus 30s
//!   background silent `RelayUpgradeScheduler`.
//! - `pacer`: microsecond leaky-bucket & frame-budget `PacketPacer` with `0x03` urgent bypass.
//! - `rs_fec`: hybrid GF(2^8) Cauchy Reed-Solomon / XOR `AdaptiveFecCodec` with SIMD acceleration.
//! - `pmtud`: RFC 8899 DPLPMTUD state machine (`1200 -> 1360 -> 1400 B` / `1120 B` blackhole).
//! - `migration`: 0-RTT connection migration (`PATH_CHALLENGE`/`PATH_RESPONSE`, `<= 3x` anti-amplification,
//!   `600 ms` protection window, PMTUD reset) and `15 s` active WAN CGNAT keepalive state machine.
//! - `congestion`: GCC-lite OWD delay-gradient congestion controller (`Underusing`/`Normal`/`Overusing`)
//!   jointly coupled with `HybridFecCodec` and `PacketPacer`.

pub mod clock_sync;
pub mod congestion;
pub mod discovery;
pub mod migration;
pub mod mux;
pub mod p2p_tunnel;
pub mod pacer;
pub mod pmtud;
pub mod port_map;
pub mod punch_cone;
pub mod rs_fec;
pub mod signal_client;
pub mod symmetric_punch;
pub mod waterfall;

pub use clock_sync::{
    ClockSyncTracker, ClockSyncUpdate, TELEMETRY_MSG_CLIENT_TELEMETRY,
    TELEMETRY_MSG_CLOCK_SYNC_REQ, TELEMETRY_MSG_CLOCK_SYNC_RESP, TELEMETRY_MSG_PATH_PROBE,
};
pub use congestion::{
    BandwidthUsage, BottleneckKind, CongestionController, CongestionSample, GCC_AIMD_BETA_DEN,
    GCC_AIMD_BETA_NUM, GCC_CONGESTED_MAX_FEC_RATIO, GCC_DECODE_FPS_HYSTERESIS_MS,
    GCC_DEFAULT_MAX_BITRATE_BPS, GCC_DEFAULT_MIN_BITRATE_BPS, GCC_DUAL_BOTTLENECK_BETA_NUM,
    GCC_HIGH_RTT_LTR_THRESHOLD_US, GCC_MD_COOLDOWN_MS, GCC_OVERUSE_TIME_THRESHOLD_MS,
    GCC_OWD_GRADIENT_OVERUSE_US, GCC_RECOVERY_GAIN_DEN, GCC_RECOVERY_GAIN_NUM,
    GCC_RECOVERY_INTERVAL_MS, GccLiteConfig, GccLiteController, RateDecision,
};
pub use migration::{
    CGNAT_KEEPALIVE_MAX_MISSED, CgnatKeepaliveStateMachine, MIGRATION_ANTI_AMPLIFICATION_FACTOR,
    MIGRATION_CHALLENGE_TIMEOUT_MS, MIGRATION_MAX_PENDING_CANDIDATES,
    MIGRATION_PROTECTION_WINDOW_MS, MigrationAction, MigrationCompleted, MigrationController,
    MigrationProtectionSignal, PATH_PROBE_ENCRYPTED_WIRE_BYTES, PATH_PROBE_FLAG_ACTIVE_ROAM,
    PATH_PROBE_FLAG_RELAY_UPGRADE, PATH_PROBE_FRAME_BYTES, PATH_PROBE_MAGIC, PathProbeFrame,
    PathProbeKind, execute_active_zero_rtt_migration,
    execute_active_zero_rtt_migration_retaining_old_socket, generate_challenge_nonce,
    send_path_probe_frame,
};
pub use discovery::{
    CODEC_MASK_AV1, CODEC_MASK_H264, CODEC_MASK_HEVC, DISCOVER_MAGIC, DISCOVER_REQ_MIN_BYTES,
    DISCOVER_RESP_BYTES, DiscoveredPeerMetadata, DiscoveryRateLimiter, InterfaceKind,
    LanDiscoverRequest, LanDiscoverResponse, LanDiscoveryEngine, MDNS_MULTICAST_V4, MDNS_UDP_PORT,
    MdnsServiceRecord, OsTag, WOL_BURST_COUNT, WOL_MAGIC_PACKET_BYTES, build_wol_magic_packet,
    crc32c, decode_discover_request, decode_discover_response, decode_mdns_query,
    decode_mdns_response, encode_discover_request, encode_discover_response, encode_mdns_ptr_query,
    encode_mdns_response, format_codec_mask, interface_penalty_us, is_excluded_virtual_interface,
    parse_codec_mask,
};
pub use mux::{DscpClass, MuxCryptoSession, MuxError, MuxEvent, SinglePortMux};
pub use p2p_tunnel::{
    P2pSessionLaunchConfig, P2pSessionStatus, PreparedP2pSocket, TunnelCandidate,
    build_stun_binding_request, local_identity_json, nat_type_from_wire, nat_type_to_wire,
    parse_stun_binding_response, poll_p2p_session_json, prepare_p2p_socket,
    prepared_socket_to_json, start_p2p_session, start_p2p_session_from_json, stop_p2p_session,
};
pub use pacer::{
    DEFAULT_MIN_PACE_INTERVAL_US, DEFAULT_PACING_GAIN_DEN, DEFAULT_PACING_GAIN_NUM,
    FRAME_PACE_BUDGET_PCT, MIN_ESTIMATED_BPS, MicrosecondPacer, PACER_SPIN_THRESHOLD_US,
};
pub use pmtud::{
    DplpmtudStateMachine, PMTUD_BASE_MTU, PMTUD_CONFIRM_ACKS, PMTUD_FALLBACK_MTU, PMTUD_MAX_MTU,
    PMTUD_MAX_PROBE_LOSSES, PMTUD_PROBE_INTERVAL_MS, PMTUD_PROBE_TIMEOUT_MS, PMTUD_STABLE_WAIT_MS,
    PMTUD_STEP1_MTU, PmtudProbeRequest, PmtudState,
};
pub use port_map::{
    ActivePortMapping, DEFAULT_NATPMP_PCP_PORT, DEFAULT_PORT_MAP_LEASE_SECS,
    EventDrivenPortMapper, NATPMP_OP_EXTERNAL_ADDR, NATPMP_OP_MAP_UDP, NATPMP_RESP_FLAG,
    NATPMP_VERSION, NatPmpExtAddrResponse, NatPmpMapResponse, PCP_MAP_PACKET_BYTES, PCP_OP_MAP,
    PCP_PROTO_UDP, PCP_RESP_FLAG, PCP_VERSION, PORT_MAP_RENEWAL_THRESHOLD_PCT, PcpMapRequest,
    PcpMapResponse, PortMapGatewayConfig, PortMapProtocol, SSDP_MULTICAST_V4,
    UPNP_MAX_HTTP_RESPONSE_BYTES, UPNP_SERVICE_WANIP_V1, UPNP_SERVICE_WANPPP_V1, UPNP_ST_IGD_V1,
    decode_natpmp_ext_addr_response,
    decode_natpmp_map_udp_response, decode_pcp_map_response, encode_natpmp_ext_addr_request,
    encode_natpmp_map_udp_request, encode_pcp_map_request, encode_pcp_map_response,
    encode_ssdp_msearch, encode_upnp_add_port_mapping_http, encode_upnp_delete_port_mapping_http,
    encode_upnp_get_external_ip_http, is_upnp_http_ok, parse_igd_control_url, parse_ssdp_location,
    parse_upnp_external_ip_response, request_natpmp_mapping, request_pcp_mapping,
    request_upnp_igd_mapping,
};
pub use punch_cone::{
    ConeWaterfallConnector, PUNCH_FLAG_IS_HOST_SENDER, PUNCH_FLAG_URGENT_UPGRADE, PUNCH_MSG_ACK,
    PUNCH_MSG_PROBE, PUNCH_MSG_RELAY_UPGRADE, PUNCH_TIER_IPV6, PUNCH_TIER_LAN, PUNCH_TIER_PORTMAP,
    PUNCH_TIER_STUN_CONE, PUNCH_TIER_SYMMETRIC, PathProbeStats, WaterfallOutcome,
    build_signed_punch_probe, compute_path_cost_us, verify_incoming_punch_probe,
};
pub use rs_fec::{
    FecDecision, FecMode, FecPolicyInput, HybridFecCodec, MAX_FEC_DATA_SHARDS,
    MAX_FEC_PARITY_SHARDS, MAX_FEC_TOTAL_SHARDS, select_adaptive_fec,
};
pub use signal_client::{
    RELAY_UDP_BIND_MAGIC, RELAY_UDP_CTRL_ACK_BYTES, RELAY_UDP_CTRL_FRAME_BYTES,
    RELAY_UDP_RELEASE_ACK_MAGIC, RELAY_UDP_RELEASE_MAGIC, RELEASE_RELAY_FRAME_BYTES,
    SIGNAL_FRAME_MAGIC, SIGNAL_FRAME_VERSION, STANDBY_HEARTBEAT_FRAME_BYTES,
    StandbyHeartbeatFrame, StandbyMsgKind, StandbyRingBuffer, StandbySignalClient, WS_OP_ACK,
    WS_OP_ADVERTISE_ENDPOINT, WS_OP_ERR, WS_OP_EXCHANGE_CANDIDATES_REQ,
    WS_OP_EXCHANGE_CANDIDATES_RESP, WS_OP_FORWARD_FRAME, WS_OP_RELAY_UPGRADED,
    WS_OP_RELEASE_RELAY, decode_advertise_frame, decode_candidate_bundle_resp,
    decode_exchange_candidates_req, decode_forward_frame, decode_release_relay_frame,
    decode_udp_relay_release_ack, encode_ack_frame, encode_advertise_frame,
    encode_candidate_bundle_resp, encode_exchange_candidates_req, encode_forward_frame,
    encode_release_relay_frame, encode_udp_relay_release_frame,
};
pub use symmetric_punch::{
    ESTIMATED_WIRE_BYTES_PER_PROBE, LINEAR_DELTA_PROBE_COUNT, MIN_EPHEMERAL_PORT,
    SymmetricPunchConfig, SymmetricPunchHit, SymmetricPunchOutcome, SymmetricPunchStats,
    build_linear_delta_ports, estimate_linear_port_delta, punch_birthday_cone_side,
    punch_birthday_nat4_side, punch_linear_delta_cone_side, punch_linear_delta_nat4_side,
    sample_unique_target_ports,
};
pub use waterfall::{
    DEFAULT_TIER12_RACE_WINDOW_MS, DIRECT_PINHOLE_INTERVAL_MS, DIRECT_PINHOLE_PROBES,
    FullWaterfallConnector, FullWaterfallOutcome, RelayReleaseBinding, RelayUpgradeScheduler,
    TIER1_PREEMPTION_GRACE_MS, VerifiedRelayUpgrade, is_global_unicast_ipv6, path_profile_for_path,
};
