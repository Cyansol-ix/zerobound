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

pub mod clock_sync;
pub mod discovery;
pub mod mux;
pub mod punch_cone;
pub mod signal_client;

pub use clock_sync::{
    ClockSyncTracker, ClockSyncUpdate, TELEMETRY_MSG_CLIENT_TELEMETRY,
    TELEMETRY_MSG_CLOCK_SYNC_REQ, TELEMETRY_MSG_CLOCK_SYNC_RESP, TELEMETRY_MSG_PATH_PROBE,
};
pub use discovery::{
    CODEC_MASK_AV1, CODEC_MASK_H264, CODEC_MASK_HEVC, DISCOVER_MAGIC, DISCOVER_REQ_MIN_BYTES,
    DISCOVER_RESP_BYTES, DiscoveryRateLimiter, InterfaceKind, LanDiscoverRequest,
    LanDiscoverResponse, LanDiscoveryEngine, MDNS_MULTICAST_V4, MDNS_UDP_PORT, MdnsServiceRecord,
    OsTag, WOL_BURST_COUNT, WOL_MAGIC_PACKET_BYTES, build_wol_magic_packet, crc32c,
    decode_discover_request, decode_discover_response, decode_mdns_query, decode_mdns_response,
    encode_discover_request, encode_discover_response, encode_mdns_ptr_query, encode_mdns_response,
    format_codec_mask, interface_penalty_us, is_excluded_virtual_interface, parse_codec_mask,
};
pub use mux::{DscpClass, MuxCryptoSession, MuxError, MuxEvent, SinglePortMux};
pub use punch_cone::{
    ConeWaterfallConnector, PUNCH_FLAG_IS_HOST_SENDER, PUNCH_FLAG_URGENT_UPGRADE, PUNCH_MSG_ACK,
    PUNCH_MSG_PROBE, PUNCH_MSG_RELAY_UPGRADE, PUNCH_TIER_IPV6, PUNCH_TIER_LAN, PUNCH_TIER_PORTMAP,
    PUNCH_TIER_STUN_CONE, PUNCH_TIER_SYMMETRIC, PathProbeStats, WaterfallOutcome,
    build_signed_punch_probe, compute_path_cost_us, verify_incoming_punch_probe,
};
pub use signal_client::{
    SIGNAL_FRAME_MAGIC, SIGNAL_FRAME_VERSION, STANDBY_HEARTBEAT_FRAME_BYTES,
    StandbyHeartbeatFrame, StandbyMsgKind, StandbyRingBuffer, StandbySignalClient, WS_OP_ACK,
    WS_OP_ADVERTISE_ENDPOINT, WS_OP_EXCHANGE_CANDIDATES_REQ, WS_OP_EXCHANGE_CANDIDATES_RESP,
    WS_OP_FORWARD_FRAME, decode_advertise_frame, decode_candidate_bundle_resp,
    decode_exchange_candidates_req, decode_forward_frame, encode_ack_frame, encode_advertise_frame,
    encode_candidate_bundle_resp, encode_exchange_candidates_req, encode_forward_frame,
};
