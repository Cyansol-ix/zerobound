use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio_tungstenite::tungstenite::Message;
use zb_crypto::{CipherSuite, CryptoError, ZbAeadCipher};
use zb_net::{
    CODEC_MASK_AV1, CODEC_MASK_H264, CODEC_MASK_HEVC, CandidateKind, ClockSyncTracker,
    ConeWaterfallConnector, DISCOVER_REQ_MIN_BYTES, DISCOVER_RESP_BYTES, DiscoveryRateLimiter,
    DiscoveryService, DscpClass, InterfaceKind, LanDiscoverRequest, LanDiscoverResponse,
    LanDiscoveryEngine, LocalEndpointProfile, MdnsServiceRecord, MuxCryptoSession, MuxError,
    MuxEvent, NatBehaviorType, NetCandidate, OsTag, PUNCH_MSG_PROBE, PUNCH_TIER_LAN,
    PUNCH_TIER_STUN_CONE, PeerCandidateBundle, STANDBY_HEARTBEAT_FRAME_BYTES, SignalingTransport,
    SinglePortMux, StandbyHeartbeatFrame, StandbyMsgKind, StandbyRingBuffer, StandbySignalClient,
    WOL_BURST_COUNT, WOL_MAGIC_PACKET_BYTES, WaterfallConnector, build_signed_punch_probe,
    build_wol_magic_packet, compute_path_cost_us, decode_advertise_frame, decode_discover_request,
    decode_discover_response, decode_exchange_candidates_req, decode_forward_frame,
    decode_mdns_query, decode_mdns_response, encode_ack_frame, encode_candidate_bundle_resp,
    encode_discover_request, encode_discover_response, encode_mdns_ptr_query, encode_mdns_response,
    interface_penalty_us, is_excluded_virtual_interface,
};
use zb_proto::wire::{
    SLOT_OUTER_HEADER_OFFSET, slot_payload_slice, write_punch_probe, write_telemetry_packet,
};
use zb_proto::{
    ArenaSlabPool, ChannelId, DeviceCode9, DeviceId, MDNS_SERVICE_TYPE, NetPathType,
    PACKET_HEADROOM_BYTES, SIGNAL_STANDBY_RING_BYTES, TelemetrySyncPacket,
};

// ============================================================================
// Thread-Local Allocation Counter for Strict Zero-Alloc Hot-Path Assertions
// ============================================================================

struct CountingAllocator;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` while incrementing a thread-local counter
// when explicitly armed by `assert_zero_allocs`. No re-entrancy or UB.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                ALLOC_COUNT.with(|c| c.set(c.get() + 1));
            }
        });
        // SAFETY: Forwarding to the system global allocator with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarding to the system global allocator with matching pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn count_allocs<T>(f: impl FnOnce() -> T) -> (T, usize) {
    ALLOC_COUNT.with(|c| c.set(0));
    COUNTING_ACTIVE.with(|a| a.set(true));
    let out = f();
    COUNTING_ACTIVE.with(|a| a.set(false));
    let n = ALLOC_COUNT.with(|c| c.get());
    (out, n)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_millis() as u64
}

// ============================================================================
// 1. Discovery Tests: mDNS, UDP 47988 Anti-Reflection, Interface Filter, WOL
// ============================================================================

#[test]
fn mdns_query_and_response_roundtrip() {
    let mut qbuf = [0u8; 128];
    let qlen = encode_mdns_ptr_query(MDNS_SERVICE_TYPE, &mut qbuf).expect("encode query");
    let decoded_q = decode_mdns_query(&qbuf[..qlen])
        .expect("decode query")
        .expect("PTR query");
    assert_eq!(decoded_q, MDNS_SERVICE_TYPE);

    let record = MdnsServiceRecord {
        instance_name: format!("7a9f2c-MacBookPro.{MDNS_SERVICE_TYPE}"),
        host_name: "MacBookPro.local.".to_string(),
        device_id: DeviceId([0x11; 16]),
        fingerprint8: [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x23, 0x45, 0x67],
        os_tag: OsTag::MacOs,
        codec_mask: CODEC_MASK_H264 | CODEC_MASK_HEVC | CODEC_MASK_AV1,
        media_port: 47992,
        device_name: "MacBookPro-M4".to_string(),
        protocol_ver: 1,
        ipv4_addrs: vec![Ipv4Addr::new(192, 168, 1, 42)],
        ipv6_addrs: vec![Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x42)],
    };

    let mut rbuf = [0u8; 1024];
    let rlen = encode_mdns_response(&record, 120, &mut rbuf).expect("encode response");
    let decoded = decode_mdns_response(&rbuf[..rlen])
        .expect("decode response")
        .expect("valid ZeroBound record");

    assert_eq!(decoded, record);
}

#[test]
fn udp_47988_discover_roundtrip_and_anti_reflection() {
    let req = LanDiscoverRequest {
        os_tag: OsTag::Windows,
        caps_flags: CODEC_MASK_H264 | CODEC_MASK_HEVC,
        nonce: [0xA5; 16],
        client_device_id: DeviceId([0x22; 16]),
    };

    let mut req_buf = [0u8; DISCOVER_REQ_MIN_BYTES];
    let req_len = encode_discover_request(&req, &mut req_buf);
    assert_eq!(req_len, 256);

    let decoded_req = decode_discover_request(&req_buf).expect("valid 256B request");
    assert_eq!(decoded_req, req);

    // Anti-reflection: packets shorter than 256B MUST be rejected.
    assert!(decode_discover_request(&req_buf[..128]).is_err());
    assert!(decode_discover_request(&req_buf[..255]).is_err());

    // Anti-reflection: non-zero padding in [128..256] MUST be rejected.
    let mut bad_pad = req_buf;
    bad_pad[200] = 0x01;
    assert!(decode_discover_request(&bad_pad).is_err());

    // Corrupted CRC32C MUST be rejected.
    let mut bad_crc = req_buf;
    bad_crc[124] ^= 0xFF;
    assert!(decode_discover_request(&bad_crc).is_err());

    // Response roundtrip (128B -> 0.5x amplification factor).
    let resp = LanDiscoverResponse {
        os_tag: OsTag::MacOs,
        caps_flags: CODEC_MASK_H264 | CODEC_MASK_HEVC | CODEC_MASK_AV1,
        service_port: 47990,
        nonce: req.nonce,
        device_id: DeviceId([0x33; 16]),
        pubkey_fingerprint16: [0x77; 16],
        device_name: "Studio-Host".to_string(),
    };
    let mut resp_buf = [0u8; DISCOVER_RESP_BYTES];
    let resp_len = encode_discover_response(&resp, &mut resp_buf);
    assert_eq!(resp_len, 128);

    let decoded_resp =
        decode_discover_response(&resp_buf, Some(&req.nonce)).expect("valid 128B response");
    assert_eq!(decoded_resp, resp);

    // Nonce mismatch MUST be rejected.
    let wrong_nonce = [0x00; 16];
    assert!(decode_discover_response(&resp_buf, Some(&wrong_nonce)).is_err());
}

#[test]
fn virtual_interface_filter_and_wol_magic_packet() {
    let excluded = [
        "docker0",
        "veth9c21a4",
        "vmnet8",
        "utun3",
        "vEthernet (Default Switch)",
        "awdl0",
        "llw0",
        "tailscale0",
        "vboxnet0",
        "bridge100",
        "lo0",
    ];
    for iface in excluded {
        assert!(
            is_excluded_virtual_interface(iface),
            "expected virtual interface '{iface}' to be excluded"
        );
    }

    let physical = ["en0", "en1", "eth0", "enp3s0", "wlan0", "Ethernet", "Wi-Fi"];
    for iface in physical {
        assert!(
            !is_excluded_virtual_interface(iface),
            "expected physical interface '{iface}' NOT to be excluded"
        );
    }

    assert_eq!(interface_penalty_us(InterfaceKind::WiredHighSpeed), 0);
    assert_eq!(interface_penalty_us(InterfaceKind::WifiHighBand), 800);
    assert_eq!(interface_penalty_us(InterfaceKind::VirtualOrTunnel), 50_000);

    // WOL 102-byte magic packet verification.
    let mac = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
    let magic = build_wol_magic_packet(mac);
    assert_eq!(magic.len(), WOL_MAGIC_PACKET_BYTES);
    assert_eq!(&magic[0..6], &[0xFF; 6]);
    for i in 0..16 {
        let start = 6 + i * 6;
        assert_eq!(&magic[start..start + 6], &mac);
    }
}

#[tokio::test]
async fn wol_fires_three_magic_packets_and_lan_scan_fallback_works() {
    // 1. Verify send_wol emits 3x 102-byte magic packets to target UDP endpoint.
    let wol_rx = UdpSocket::bind("127.0.0.1:0").await.expect("bind wol rx");
    let wol_addr = wol_rx.local_addr().expect("wol local addr");
    let engine = LanDiscoveryEngine::new(DeviceId([0x01; 16]), OsTag::MacOs, CODEC_MASK_H264);
    let mac = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
    engine.send_wol(mac, wol_addr).expect("send_wol");

    let expected_magic = build_wol_magic_packet(mac);
    let mut buf = [0u8; 256];
    for i in 0..WOL_BURST_COUNT {
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), wol_rx.recv_from(&mut buf))
            .await
            .expect("wol timeout")
            .expect("wol recv");
        assert_eq!(n, WOL_MAGIC_PACKET_BYTES, "packet {i} must be 102B");
        assert_eq!(&buf[..n], &expected_magic);
    }

    // 2. Verify scan_lan falls back to UDP 47988 when mDNS receives no answer.
    let silent_mdns = UdpSocket::bind("127.0.0.1:0").await.expect("bind silent mdns");
    let fallback_responder = UdpSocket::bind("127.0.0.1:0").await.expect("bind 47988 mock");
    let fallback_addr = fallback_responder.local_addr().expect("fallback addr");

    let host_id = DeviceId([0x99; 16]);
    let responder_task = tokio::spawn(async move {
        let mut rl = DiscoveryRateLimiter::new();
        let host_profile = LanDiscoverResponse {
            os_tag: OsTag::Windows,
            caps_flags: CODEC_MASK_H264 | CODEC_MASK_HEVC | CODEC_MASK_AV1,
            service_port: 47995,
            nonce: [0u8; 16],
            device_id: host_id,
            pubkey_fingerprint16: [0x5A; 16],
            device_name: "Win11-GamingRig".to_string(),
        };
        let mut rx = [0u8; 512];
        if let Ok(Ok((n, src))) =
            tokio::time::timeout(Duration::from_secs(2), fallback_responder.recv_from(&mut rx)).await
        {
            if let Some(reply) =
                LanDiscoveryEngine::handle_discover_request(&rx[..n], src.ip(), &mut rl, &host_profile)
            {
                let _ = fallback_responder.send_to(&reply, src).await;
            }
        }
    });

    let scanner = LanDiscoveryEngine::with_endpoints(
        DeviceId([0x02; 16]),
        OsTag::MacOs,
        CODEC_MASK_H264,
        silent_mdns.local_addr().expect("silent addr"),
        fallback_addr,
        40,
    );
    let found = scanner.scan_lan(200).await.expect("scan_lan");
    responder_task.await.expect("responder join");

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].device_id, host_id);
    assert_eq!(found[0].candidates[0].addr.port(), 47995);
}

#[tokio::test]
async fn discovery_preserves_android_and_unknown_os_tags_without_windows_fallback() {
    // 1. TXT and binary OsTag decoding must distinguish Android/iOS/macOS/Windows/Linux/Unknown.
    assert_eq!(OsTag::from_txt_str("and"), Some(OsTag::Android));
    assert_eq!(OsTag::from_txt_str("Android"), Some(OsTag::Android));
    assert_eq!(OsTag::from_txt_str("harmonyos"), Some(OsTag::Android));
    assert_eq!(OsTag::from_txt_str("macOS"), Some(OsTag::MacOs));
    assert_eq!(OsTag::from_txt_str("Windows"), Some(OsTag::Windows));
    assert_eq!(OsTag::from_txt_str("iOS"), Some(OsTag::Ios));
    assert_eq!(OsTag::from_txt_str("unknown"), Some(OsTag::Unknown));
    assert_eq!(OsTag::from_txt_str("unrecognized-os"), None);
    assert_eq!(OsTag::Android.canonical_label(), "Android");
    assert_eq!(OsTag::Unknown.canonical_label(), "Unknown");

    // 2. Unrecognized binary OS byte in UDP 47988 must decode to OsTag::Unknown, not Windows/Linux.
    let mut raw_resp = [0u8; DISCOVER_RESP_BYTES];
    let sample_resp = LanDiscoverResponse {
        os_tag: OsTag::Android,
        caps_flags: CODEC_MASK_H264,
        service_port: 47990,
        nonce: [0x42; 16],
        device_id: DeviceId([0x66; 16]),
        pubkey_fingerprint16: [0x12; 16],
        device_name: "Xiaomi 23116PN5BC".to_string(),
    };
    encode_discover_response(&sample_resp, &mut raw_resp);
    let decoded_android =
        decode_discover_response(&raw_resp, Some(&sample_resp.nonce)).expect("decode android");
    assert_eq!(decoded_android.os_tag, OsTag::Android);
    assert_eq!(decoded_android.device_name, "Xiaomi 23116PN5BC");

    // Mutate os_tag byte to an unknown value (0xFE) and recompute CRC32C.
    raw_resp[6] = 0xFE;
    let crc = zb_net::crc32c(&raw_resp[0..124]);
    raw_resp[124..128].copy_from_slice(&crc.to_le_bytes());
    let decoded_unknown =
        decode_discover_response(&raw_resp, Some(&sample_resp.nonce)).expect("decode unknown");
    assert_eq!(decoded_unknown.os_tag, OsTag::Unknown);

    // 3. scan_lan_detailed preserves Android platform metadata & device_name end-to-end.
    let silent_mdns = UdpSocket::bind("127.0.0.1:0").await.expect("bind silent mdns");
    let fallback_responder = UdpSocket::bind("127.0.0.1:0").await.expect("bind android mock");
    let fallback_addr = fallback_responder.local_addr().expect("fallback addr");

    let android_id = DeviceId([0xA7; 16]);
    let responder_task = tokio::spawn(async move {
        let mut rl = DiscoveryRateLimiter::new();
        let host_profile = LanDiscoverResponse {
            os_tag: OsTag::Android,
            caps_flags: CODEC_MASK_H264 | CODEC_MASK_HEVC,
            service_port: 47990,
            nonce: [0u8; 16],
            device_id: android_id,
            pubkey_fingerprint16: [0x9B; 16],
            device_name: "Xiaomi 23116PN5BC".to_string(),
        };
        let mut rx = [0u8; 512];
        if let Ok(Ok((n, src))) =
            tokio::time::timeout(Duration::from_secs(2), fallback_responder.recv_from(&mut rx)).await
        {
            if let Some(reply) =
                LanDiscoveryEngine::handle_discover_request(&rx[..n], src.ip(), &mut rl, &host_profile)
            {
                let _ = fallback_responder.send_to(&reply, src).await;
            }
        }
    });

    let scanner = LanDiscoveryEngine::with_endpoints(
        DeviceId([0x09; 16]),
        OsTag::MacOs,
        CODEC_MASK_H264,
        silent_mdns.local_addr().expect("silent addr"),
        fallback_addr,
        40,
    );
    let detailed = scanner.scan_lan_detailed(200).await.expect("scan_lan_detailed");
    responder_task.await.expect("responder join");

    assert_eq!(detailed.len(), 1);
    assert_eq!(detailed[0].profile.device_id, android_id);
    assert_eq!(detailed[0].os_tag, OsTag::Android);
    assert_eq!(detailed[0].device_name, "Xiaomi 23116PN5BC");
}

// ============================================================================
// 2. SinglePortMux: Port Stepping, 5-Channel Encrypted Loopback, Anti-Replay,
//    Forged Packet Rejection & 0-RTT Migration
// ============================================================================

#[tokio::test]
async fn single_port_mux_five_channels_aead_antireplay_and_migration() {
    // Test automatic port stepping when initial port is occupied.
    let blocker = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Cs4,
    )
    .expect("bind blocker");
    let blocked_port = blocker.local_port();
    let stepped = SinglePortMux::bind_stepping(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        blocked_port,
        blocked_port.saturating_add(10),
        DscpClass::Cs4,
    )
    .expect("step past occupied port");
    assert_ne!(stepped.local_port(), blocked_port);
    drop(blocker);
    drop(stepped);

    // Real two-socket encrypted 5-channel loopback test.
    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Cs4,
    )
    .expect("bind host mux");
    let client_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Ef,
    )
    .expect("bind client mux");

    let key_h2c = [0x41u8; 32];
    let key_c2h = [0x42u8; 32];
    let session_id = 0xDEAD_BEEFu32;

    let mut host_sess = MuxCryptoSession::new(
        session_id,
        true,
        1,
        ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &key_h2c).expect("tx cipher"),
        ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &key_c2h).expect("rx cipher"),
        client_mux.local_addr(),
    );
    let mut client_sess = MuxCryptoSession::new(
        session_id,
        false,
        1,
        ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &key_c2h).expect("tx cipher"),
        ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &key_h2c).expect("rx cipher"),
        host_mux.local_addr(),
    );

    let mut host_pool = ArenaSlabPool::new();
    let mut client_pool = ArenaSlabPool::new();
    let initial_avail = host_pool.available();

    let channels = [
        (ChannelId::VideoStream, b"video-nalu-slice-0".as_slice()),
        (ChannelId::AudioStream, b"opus-48k-5ms-frame".as_slice()),
        (ChannelId::RealtimeInput, b"mouse-rel-dx12-dy-4".as_slice()),
        (ChannelId::ReliableControl, b"arq-stream0-switch".as_slice()),
        (ChannelId::ProbeHeartbeat, b"ptp-lite-t1-t4-sync".as_slice()),
    ];

    for (ch, msg) in channels {
        host_mux
            .send_encrypted_from_pool(
                &mut host_pool,
                &mut host_sess,
                ch,
                ch == ChannelId::RealtimeInput,
                client_mux.local_addr(),
                |dst| {
                    dst[..msg.len()].copy_from_slice(msg);
                    Ok(msg.len())
                },
            )
            .await
            .expect("send encrypted channel");

        let rx_idx = client_pool.acquire().expect("acquire rx slot");
        let event = {
            let slot = client_pool.slot_mut(rx_idx).expect("rx slot");
            client_mux
                .recv_dispatch_slot(slot, Some(&mut client_sess))
                .await
                .expect("recv encrypted channel")
        };
        match event {
            MuxEvent::EncryptedData {
                channel,
                payload_len,
                migrated,
                ..
            } => {
                assert_eq!(channel, ch);
                assert_eq!(payload_len, msg.len());
                assert!(!migrated);
                let slot = client_pool.slot_ref(rx_idx).expect("rx slot ref");
                assert_eq!(slot_payload_slice(slot).expect("payload slice"), msg);
            }
            other => panic!("unexpected mux event: {other:?}"),
        }
        client_pool.release(rx_idx).expect("release rx slot");
    }

    // Verify zero slab leaks.
    assert_eq!(host_pool.available(), initial_avail);
    assert_eq!(client_pool.available(), initial_avail);

    // Capture a real encrypted wire datagram to test Replay Rejection AND Tamper Rejection.
    let tx_idx = host_pool.acquire().expect("acquire tx slot");
    let captured_wire: Vec<u8> = {
        let slot = host_pool.slot_mut(tx_idx).expect("tx slot");
        let body = b"replay-test-payload";
        slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + body.len()].copy_from_slice(body);
        host_mux
            .send_encrypted_slot(
                &mut host_sess,
                slot,
                ChannelId::VideoStream,
                body.len(),
                false,
                client_mux.local_addr(),
            )
            .await
            .expect("send replay sample");
        slot.buf[SLOT_OUTER_HEADER_OFFSET
            ..SLOT_OUTER_HEADER_OFFSET + (slot.total_wire_len as usize)]
            .to_vec()
    };
    host_pool.release(tx_idx).expect("release tx slot");

    // 1st delivery succeeds.
    let rx_idx = client_pool.acquire().expect("rx slot");
    {
        let slot = client_pool.slot_mut(rx_idx).expect("rx slot mut");
        let ev = client_mux
            .recv_dispatch_slot(slot, Some(&mut client_sess))
            .await
            .expect("first delivery ok");
        assert!(matches!(ev, MuxEvent::EncryptedData { .. }));
    }
    let committed_highest = client_sess.anti_replay().highest_seq();

    // 2nd identical delivery MUST be rejected by AntiReplayTracker before decryption!
    host_mux
        .send_raw(&captured_wire, client_mux.local_addr())
        .await
        .expect("re-send replay wire");
    {
        let slot = client_pool.slot_mut(rx_idx).expect("rx slot mut");
        let err = client_mux
            .recv_dispatch_slot(slot, Some(&mut client_sess))
            .await
            .expect_err("replayed packet must be rejected");
        assert!(matches!(
            err,
            MuxError::Crypto(CryptoError::ReplayRejected(_))
        ));
    }

    // Forged packet with huge spoofed sequence number MUST fail AEAD and NOT pollute highest_seq!
    let mut forged = captured_wire.clone();
    // Overwrite PacketSeq (bytes 8..12) with 0x0FFF_FFFF and flip a ciphertext byte.
    forged[8..12].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
    forged[12] ^= 0xFF;
    host_mux
        .send_raw(&forged, client_mux.local_addr())
        .await
        .expect("send forged packet");
    {
        let slot = client_pool.slot_mut(rx_idx).expect("rx slot mut");
        let err = client_mux
            .recv_dispatch_slot(slot, Some(&mut client_sess))
            .await
            .expect_err("forged packet must fail AEAD");
        assert!(matches!(err, MuxError::Crypto(CryptoError::AuthFailed)));
        assert_eq!(
            client_sess.anti_replay().highest_seq(),
            committed_highest,
            "forged high-seq packet must NEVER advance anti-replay window"
        );
    }

    // Zero-allocation assertion on synchronous dispatch_inbound_slot!
    let tx_idx2 = host_pool.acquire().expect("tx slot2");
    let wire_for_zero_alloc = {
        let slot = host_pool.slot_mut(tx_idx2).expect("tx slot2 mut");
        let pkt = TelemetrySyncPacket {
            t1_send_us: 100,
            t2_recv_us: 200,
            t3_reply_us: 250,
            probe_seq: 7,
            decode_p50_us: 1200,
            decode_p95_us: 1800,
            rx_bitrate_kbps: 25_000,
            last_decoded_frame_id: 99,
            owd_gradient_us: 12,
            loss_rate_permille: 0,
            jitter_buffer_us: 500,
            burst_loss_x100: 100,
            msg_kind: 3,
            render_queue_depth: 1,
        };
        let n = write_telemetry_packet(
            &pkt,
            &mut slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + 64],
        )
        .expect("write telemetry");
        host_mux
            .send_encrypted_slot(
                &mut host_sess,
                slot,
                ChannelId::ProbeHeartbeat,
                n,
                false,
                client_mux.local_addr(),
            )
            .await
            .expect("send telemetry");
        slot.buf[SLOT_OUTER_HEADER_OFFSET
            ..SLOT_OUTER_HEADER_OFFSET + (slot.total_wire_len as usize)]
            .to_vec()
    };
    host_pool.release(tx_idx2).expect("release tx2");

    // Receive from a NEW source address to verify 0-RTT migration AND zero heap allocations.
    let migrated_src = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 54321);
    {
        let slot = client_pool.slot_mut(rx_idx).expect("rx slot mut");
        slot.buf[SLOT_OUTER_HEADER_OFFSET..SLOT_OUTER_HEADER_OFFSET + wire_for_zero_alloc.len()]
            .copy_from_slice(&wire_for_zero_alloc);
        let (res, allocs) = count_allocs(|| {
            client_mux.dispatch_inbound_slot(
                slot,
                wire_for_zero_alloc.len(),
                migrated_src,
                Some(&mut client_sess),
            )
        });
        assert_eq!(
            allocs, 0,
            "dispatch_inbound_slot hot path must perform ZERO heap allocations"
        );
        match res.expect("0-RTT migrated packet valid") {
            MuxEvent::EncryptedData {
                channel, migrated, ..
            } => {
                assert_eq!(channel, ChannelId::ProbeHeartbeat);
                assert!(migrated);
                assert_eq!(client_sess.active_peer_addr(), migrated_src);
            }
            other => panic!("expected EncryptedData, got {other:?}"),
        }
    }
    client_pool.release(rx_idx).expect("release rx");
}

// ============================================================================
// 3. StandbySignalClient: 8 KiB Ring Wraparound Zero-Alloc + WebSocket Exchange
// ============================================================================

#[test]
fn standby_ring_8kib_heartbeat_wraparound_zero_alloc() {
    let mut ring = StandbyRingBuffer::new();
    assert_eq!(ring.capacity(), SIGNAL_STANDBY_RING_BYTES);
    assert_eq!(ring.capacity(), 8192);

    // Pre-offset read/write cursor by 7 bytes so every 16B frame crosses the 8192B wrap boundary.
    ring.push_bytes(&[0u8; 7]).expect("prime offset");
    let mut scratch = [0u8; 7];
    assert!(ring.pop_exact(&mut scratch));

    let client = StandbySignalClient::new("ws://127.0.0.1:0/ws");

    // Run 2,000 16-byte heartbeat frames (32,000 bytes -> ~4 full 8 KiB wraparounds)
    // and mathematically verify ZERO heap allocations during the standby loop!
    let ((), allocs) = count_allocs(|| {
        let mut raw = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
        for seq in 1u32..=2_000 {
            let ts = 1_700_000_000_000u64 + (seq as u64) * 45_000;
            let ping = StandbyHeartbeatFrame::new_ping(seq, ts);
            ring.push_heartbeat(&ping).expect("push ping");
            let decoded = ring
                .pop_heartbeat()
                .expect("decode ping")
                .expect("frame present");
            assert_eq!(decoded, ping);

            // Also verify StandbySignalClient's 8 KiB TX/RX rings do zero allocations.
            let enqueued = client.enqueue_standby_ping(ts).expect("enqueue ping");
            assert!(client.drain_tx_heartbeat(&mut raw).expect("drain tx"));
            let pong = StandbyHeartbeatFrame::new_pong(enqueued.seq, ts + 12);
            pong.encode_into(&mut raw);
            // Feed in split chunks (5B + 11B) to exercise ring assembly across wrap boundaries.
            client.feed_rx_bytes(&raw[..5]).expect("feed part 1");
            assert!(client.poll_rx_heartbeat().expect("incomplete").is_none());
            client.feed_rx_bytes(&raw[5..]).expect("feed part 2");
            let got = client
                .poll_rx_heartbeat()
                .expect("complete pong")
                .expect("pong frame");
            assert_eq!(got, pong);
            assert_eq!(got.msg_kind, StandbyMsgKind::Pong);
        }
    });

    assert_eq!(
        allocs, 0,
        "Standby 8 KiB ring buffer heartbeat loop MUST perform ZERO dynamic heap allocations"
    );
    assert_eq!(client.heartbeat_interval_secs(), 45);
    assert!(ring.is_empty());
}

#[tokio::test]
async fn standby_signal_tcp_heartbeat_and_websocket_candidate_exchange() {
    // Part A: Raw 16B binary heartbeat tick over local TCP stream.
    let hb_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind hb");
    let hb_addr = hb_listener.local_addr().expect("hb addr");
    let hb_server = tokio::spawn(async move {
        let (mut sock, _) = hb_listener.accept().await.expect("accept hb");
        let mut req = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
        sock.read_exact(&mut req).await.expect("read ping");
        let ping = StandbyHeartbeatFrame::decode(&req).expect("decode ping");
        assert_eq!(ping.msg_kind, StandbyMsgKind::Ping);
        let pong = StandbyHeartbeatFrame::new_pong(ping.seq, ping.timestamp_ms + 5);
        let mut resp = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
        pong.encode_into(&mut resp);
        sock.write_all(&resp).await.expect("write pong");
    });

    let client = StandbySignalClient::new("ws://127.0.0.1:1/ws");
    let mut stream = tokio::net::TcpStream::connect(hb_addr)
        .await
        .expect("connect hb");
    let pong = client
        .run_standby_heartbeat_tick(&mut stream, 123_456)
        .await
        .expect("heartbeat tick");
    hb_server.await.expect("hb server join");
    assert_eq!(pong.msg_kind, StandbyMsgKind::Pong);
    assert_eq!(pong.timestamp_ms, 123_461);
    assert_eq!(client.last_pong_ms(), 123_461);

    // Part B: Active WebSocket binary signaling (advertise, exchange_candidates, send_signaling_frame).
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
    let ws_addr = ws_listener.local_addr().expect("ws addr");

    let expected_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0xBB; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 7,
            kind: CandidateKind::ServerReflexive,
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5)), 47990),
            priority: 1200,
        }],
        punch_start_unix_ms: 1_750_000_000_000,
        punch_key: [0xCD; 32],
        session_token: 0x1234_5678,
        relay_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 47999)),
    };
    let expected_bundle_srv = expected_bundle.clone();

    let ws_server = tokio::spawn(async move {
        for expected_call in 0..3 {
            let (tcp, _) = ws_listener.accept().await.expect("accept ws");
            let mut ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("ws handshake");
            if let Some(Ok(Message::Binary(data))) = ws.next().await {
                match expected_call {
                    0 => {
                        let prof = decode_advertise_frame(&data).expect("decode advertise");
                        assert_eq!(prof.device_id, DeviceId([0xAA; 16]));
                        ws.send(Message::Binary(encode_ack_frame().to_vec()))
                            .await
                            .expect("send ack");
                    }
                    1 => {
                        let (peer, cands) =
                            decode_exchange_candidates_req(&data).expect("decode exchange");
                        assert_eq!(peer, DeviceId([0xBB; 16]));
                        assert_eq!(cands.len(), 1);
                        let resp = encode_candidate_bundle_resp(&expected_bundle_srv);
                        ws.send(Message::Binary(resp)).await.expect("send bundle");
                    }
                    2 => {
                        let (peer, payload) =
                            decode_forward_frame(&data).expect("decode forward");
                        assert_eq!(peer, DeviceId([0xBB; 16]));
                        assert_eq!(payload, b"punch-sync-ready");
                        ws.send(Message::Binary(encode_ack_frame().to_vec()))
                            .await
                            .expect("send ack");
                    }
                    _ => unreachable!(),
                }
            }
        }
    });

    let ws_client = StandbySignalClient::new(format!("ws://{ws_addr}/signal"));
    let local_profile = LocalEndpointProfile {
        device_id: DeviceId([0xAA; 16]),
        device_code: Some(DeviceCode9(123_456_789)),
        ed25519_public: [0x11; 32],
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 1,
            kind: CandidateKind::HostLan,
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 47990),
            priority: 2000,
        }],
    };
    ws_client
        .advertise_endpoint(&local_profile)
        .await
        .expect("advertise_endpoint");

    let got_bundle = ws_client
        .exchange_candidates(&DeviceId([0xBB; 16]), &local_profile.candidates)
        .await
        .expect("exchange_candidates");
    assert_eq!(got_bundle.peer_id, expected_bundle.peer_id);
    assert_eq!(got_bundle.punch_key, expected_bundle.punch_key);
    assert_eq!(got_bundle.session_token, expected_bundle.session_token);
    assert_eq!(got_bundle.candidates, expected_bundle.candidates);
    assert_eq!(got_bundle.relay_addr, expected_bundle.relay_addr);

    ws_client
        .send_signaling_frame(&DeviceId([0xBB; 16]), b"punch-sync-ready")
        .await
        .expect("send_signaling_frame");

    ws_server.await.expect("ws server join");
}

// ============================================================================
// 4. ClockSyncTracker: Pure RTT, Lowest-3-of-10 Offset Filter, Crystal Drift & OWD
// ============================================================================

#[test]
fn clock_sync_rtt_lowest3_offset_drift_and_owd_gradient() {
    let mut tracker = ClockSyncTracker::new();

    // True static offset: host_clock = client_clock + 50_000 us.
    // Feed 10 samples: 3 clean symmetric low-RTT (RTT=1000 us, peer_proc=200 us)
    // and 7 noisy asymmetric queueing samples (upward queueing spike = +8000..+14000 us).
    let true_offset: i64 = 50_000;
    for i in 0..10u64 {
        let t1 = 1_000_000 + i * 50_000;
        let (fwd_delay, rev_delay) = if i == 2 || i == 5 || i == 8 {
            (500u64, 500u64) // Clean lowest RTT = 1000 us
        } else {
            (500 + 8_000 + i * 500, 500) // Asymmetric queueing spike
        };
        let peer_proc = 200u64;
        let t2 = (t1 as i64 + true_offset) as u64 + fwd_delay;
        let t3 = t2 + peer_proc;
        let t4 = t1 + fwd_delay + peer_proc + rev_delay;

        let req = ClockSyncTracker::build_sync_request(i as u32, t1);
        let resp = ClockSyncTracker::build_sync_response(&req, t2, t3);
        let upd = tracker.process_sync_packet(&resp, t4);

        assert_eq!(upd.rtt_us, fwd_delay + rev_delay);
    }

    // Lowest 3 of last 10 samples are the 3 clean ones -> offset MUST equal 50_000.0 exactly!
    assert!(
        (tracker.estimated_offset_us() - true_offset as f64).abs() < 1.0,
        "expected offset ~50000 us, got {}",
        tracker.estimated_offset_us()
    );
    assert_eq!(tracker.min_rtt_us(), Some(1_000));

    // Linear crystal drift slope test: simulate +50 ppm (+50 us per second) over 10 seconds.
    let mut drift_tracker = ClockSyncTracker::new();
    let drift_ppm_true = 50.0f64;
    let base_offset = 10_000.0f64;
    for sec in 0..12u64 {
        let t1 = 5_000_000 + sec * 1_000_000;
        let current_offset = (base_offset + drift_ppm_true * (sec as f64)).round() as i64;
        let fwd = 400u64;
        let rev = 400u64;
        let proc_us = 100u64;
        let t2 = (t1 as i64 + current_offset) as u64 + fwd;
        let t3 = t2 + proc_us;
        let t4 = t1 + fwd + proc_us + rev;
        let req = ClockSyncTracker::build_sync_request(sec as u32, t1);
        let resp = ClockSyncTracker::build_sync_response(&req, t2, t3);
        drift_tracker.process_sync_packet(&resp, t4);
    }
    assert!(
        (drift_tracker.drift_ppm() - drift_ppm_true).abs() < 1.0,
        "expected crystal drift ~+50.0 ppm, got {} ppm",
        drift_tracker.drift_ppm()
    );

    // OWD gradient: steadily increasing queuing delay (+250 us per frame) produces positive gradient.
    let mut grad = 0i32;
    for k in 0..6u64 {
        let rx_local = 20_000_000 + k * 16_667;
        let comp_off = drift_tracker.compensated_offset_us(rx_local).round() as i64;
        let simulated_owd = 1_000 + (k as i64) * 250;
        let capture_ts = (rx_local as i64 + comp_off - simulated_owd) as u64;
        let (owd, g) = drift_tracker.record_owd_sample(capture_ts, rx_local);
        assert!((owd - simulated_owd).abs() <= 2);
        grad = g;
    }
    assert!(
        grad >= 1_000,
        "expected strong positive OWD queuing gradient, got {grad} us"
    );
}

// ============================================================================
// 5. ConeWaterfallConnector: Happy Eyeballs Scoring + Real Two-Socket Loopback
//    Tier 0 LanDirect & Tier 3 WanStunConeP2p + Forged-HMAC Probe Rejection
// ============================================================================

#[test]
fn happy_eyeballs_cost_formula_accuracy() {
    // Cost(path) = RTT_min + 2.5*Jitter + Penalty_iface + 5000*LossCount
    let wired_clean = compute_path_cost_us(400, 100, 0, 0);
    assert_eq!(wired_clean, 400 + 250);

    let wifi_clean = compute_path_cost_us(400, 100, 800, 0);
    assert_eq!(wifi_clean, 400 + 250 + 800);

    let wired_lossy = compute_path_cost_us(400, 100, 0, 1);
    assert_eq!(wired_lossy, 400 + 250 + 5000);

    assert!(wired_clean < wifi_clean);
    assert!(wifi_clean < wired_lossy);
}

#[tokio::test]
async fn tier0_lan_direct_two_socket_authenticated_punch_rejects_forged_hmac() {
    let sock_a = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind A"));
    let sock_b = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind B"));
    let attacker = UdpSocket::bind("127.0.0.1:0").await.expect("bind attacker");

    let addr_a = sock_a.local_addr().expect("addr A");
    let addr_b = sock_b.local_addr().expect("addr B");

    let punch_key = [0x5Cu8; 32];
    let wrong_key = [0x99u8; 32];
    let session_token = 0xCAFE_BABEu32;

    // Pre-inject forged HMAC probe and wrong-token probe into sock_a's receive queue!
    let forged_hmac = build_signed_punch_probe(
        &wrong_key,
        PUNCH_MSG_PROBE,
        PUNCH_TIER_LAN,
        0,
        1,
        10,
        session_token,
    );
    let wrong_token = build_signed_punch_probe(
        &punch_key,
        PUNCH_MSG_PROBE,
        PUNCH_TIER_LAN,
        0,
        1,
        20,
        session_token ^ 1,
    );
    let mut raw = [0u8; 32];
    write_punch_probe(&forged_hmac, &mut raw).expect("write forged");
    attacker.send_to(&raw, addr_a).await.expect("send forged");
    write_punch_probe(&wrong_token, &mut raw).expect("write wrong token");
    attacker.send_to(&raw, addr_a).await.expect("send wrong token");

    let bundle_for_a = PeerCandidateBundle {
        peer_id: DeviceId([0xB2; 16]),
        nat_type: NatBehaviorType::OpenInternet,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 101,
            kind: CandidateKind::HostLan,
            addr: addr_b,
            priority: 1000,
        }],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };
    let bundle_for_b = PeerCandidateBundle {
        peer_id: DeviceId([0xA1; 16]),
        nat_type: NatBehaviorType::OpenInternet,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 101,
            kind: CandidateKind::HostLan,
            addr: addr_a,
            priority: 1000,
        }],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let conn_a = ConeWaterfallConnector::new(false).with_timeouts(80, 500);
    let conn_b = ConeWaterfallConnector::new(true).with_timeouts(80, 500);

    let (res_a, res_b) = tokio::join!(
        conn_a.connect_waterfall_on_socket(&sock_a, &bundle_for_a),
        conn_b.connect_waterfall_on_socket(&sock_b, &bundle_for_b),
    );

    let out_a = res_a.expect("Tier 0 LAN punch A must succeed");
    let out_b = res_b.expect("Tier 0 LAN punch B must succeed");

    assert_eq!(out_a.path_type, NetPathType::LanDirect);
    assert_eq!(out_b.path_type, NetPathType::LanDirect);
    assert_eq!(out_a.peer_addr, addr_b);
    assert_eq!(out_b.peer_addr, addr_a);
    assert!(
        out_a.rejected_forged_probes >= 2,
        "expected >= 2 forged probes rejected, got {}",
        out_a.rejected_forged_probes
    );
}

#[tokio::test]
async fn tier3_wan_stun_cone_sync_two_socket_punch_and_trait_connector() {
    let sock_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind cone A");
    let sock_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind cone B");
    let attacker = UdpSocket::bind("127.0.0.1:0").await.expect("bind attacker");

    let addr_a = sock_a.local_addr().expect("addr A");
    let addr_b = sock_b.local_addr().expect("addr B");

    let punch_key = [0x3Eu8; 32];
    let bad_key = [0xEEu8; 32];
    let session_token = 0x9988_7766u32;
    let sync_start_ms = unix_now_ms() + 25;

    // Inject forged Cone NAT probe into sock_b.
    let forged = build_signed_punch_probe(
        &bad_key,
        PUNCH_MSG_PROBE,
        PUNCH_TIER_STUN_CONE,
        0,
        42,
        123,
        session_token,
    );
    let mut raw = [0u8; 32];
    write_punch_probe(&forged, &mut raw).expect("write forged");
    attacker.send_to(&raw, addr_b).await.expect("send forged");

    let bundle_for_a = PeerCandidateBundle {
        peer_id: DeviceId([0xD4; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 42,
            kind: CandidateKind::ServerReflexive,
            addr: addr_b,
            priority: 800,
        }],
        punch_start_unix_ms: sync_start_ms,
        punch_key,
        session_token,
        relay_addr: None,
    };
    let bundle_for_b = PeerCandidateBundle {
        peer_id: DeviceId([0xC3; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 42,
            kind: CandidateKind::ServerReflexive,
            addr: addr_a,
            priority: 800,
        }],
        punch_start_unix_ms: sync_start_ms,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let conn_a = ConeWaterfallConnector::new(false).with_timeouts(20, 800);
    let conn_b = ConeWaterfallConnector::new(true).with_timeouts(20, 800);

    let (res_a, res_b) = tokio::join!(
        conn_a.connect_waterfall_on_socket(&sock_a, &bundle_for_a),
        conn_b.connect_waterfall_on_socket(&sock_b, &bundle_for_b),
    );

    let out_a = res_a.expect("Tier 3 Cone punch A must succeed");
    let out_b = res_b.expect("Tier 3 Cone punch B must succeed");

    assert_eq!(out_a.path_type, NetPathType::WanStunConeP2p);
    assert_eq!(out_b.path_type, NetPathType::WanStunConeP2p);
    assert_eq!(out_a.peer_addr, addr_b);
    assert_eq!(out_b.peer_addr, addr_a);
    assert!(
        out_b.rejected_forged_probes >= 1,
        "forged HMAC probe must be rejected"
    );

    // Also verify the `WaterfallConnector` trait entrypoint end-to-end against a loopback responder.
    let responder_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind responder");
    let responder_addr = responder_sock.local_addr().expect("responder addr");
    let resp_task = tokio::spawn(async move {
        let mut buf = [0u8; 64];
        let mut tx = [0u8; 32];
        if let Ok(Ok((n, src))) =
            tokio::time::timeout(Duration::from_secs(1), responder_sock.recv_from(&mut buf)).await
        {
            if let Some(pkt) = zb_net::verify_incoming_punch_probe(&buf[..n], &punch_key, session_token) {
                let ack = build_signed_punch_probe(
                    &punch_key,
                    zb_net::PUNCH_MSG_ACK,
                    pkt.tier_hint,
                    zb_net::PUNCH_FLAG_IS_HOST_SENDER,
                    pkt.candidate_id,
                    pkt.tx_ts_us32,
                    session_token,
                );
                let _ = write_punch_probe(&ack, &mut tx);
                let _ = responder_sock.send_to(&tx, src).await;
            }
        }
    });

    let trait_conn = ConeWaterfallConnector::new(false)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .with_timeouts(30, 500);
    let trait_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0xE5; 16]),
        nat_type: NatBehaviorType::FullConeNat1,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 99,
            kind: CandidateKind::ServerReflexive,
            addr: responder_addr,
            priority: 900,
        }],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };
    let (tier, peer) = trait_conn
        .connect_waterfall(&trait_bundle, 0)
        .await
        .expect("WaterfallConnector trait call must succeed");
    resp_task.await.expect("responder join");

    assert_eq!(tier, NetPathType::WanStunConeP2p);
    assert_eq!(peer, responder_addr);
}
