//! Comprehensive integration tests for `zb-ffi` (M2-T5):
//! - Client session controller (`ZbClientRuntime` / `ClientRuntimeBridge`)
//! - Strict `Noise_IK` 1-RTT + bidirectional `SPAKE2` 6-digit PIN verification (with negative tests
//!   for wrong PIN, unregistered peer X25519 key, and unresponsive/forged peers)
//! - Native rendering surface zero-copy binding, hot-swap, null rejection, & `Depth <= 1` queue
//! - Lock-free SPSC high-frequency input FIFO fidelity, `InputQueueFull` anti-stuck-key state
//!   preservation, & encrypted `0x03` TX
//! - Anti-stuck-key `release_all_keys()` emission on disconnect
//! - Local 16-byte binary IPC (`LocalDaemonIpcClient`) byte-for-byte compatible with
//!   `zb-daemon/src/imp/ipc_server.rs` over real Unix Domain Socket
//! - Full C ABI (`extern "C"`) null-pointer defense, clamping, and closed-loop invocation.

use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicU64};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use zb_audio::{
    build_audio_codec_flags, pack_audio_packet, AudioFrameDuration, AudioStreamConfig,
    LowDelayAudioCodec, OpusStreamCodec,
};
use zb_crypto::{
    preferred_cipher_suite, InMemoryTrustStore, LocalDeviceKeypair, NoiseHandshakeSession,
    NoiseIkSession, NoiseTransportKeys, Spake2Pairer, Spake2PairingSession, TrustStore,
    TrustedPeerRecord,
};
use zb_ffi::{
    classify_net_path, create_session_input_pipe, decode_zb_input_entry, ClientRuntimeBridge,
    ClientRuntimeConfig, FfiError, NativeSurfaceKind, SurfaceHandleBinding, ZbClientRuntime,
    ZbCodecType, ZbInputEvent, ZbLinkBadge, ZbStreamConfig, ZeroCopyFrameDescriptor,
    ZeroCopyPresentPipeline, INPUT_EV_KEY, INPUT_EV_RELEASE_ALL, INPUT_HEADER_FLAG_RELEASE_ALL,
    INPUT_SPSC_CAPACITY,
};
use zb_input::{
    compress_cursor_shape, encode_cursor_shape_def_frame, CursorPixelFormat, HudLayoutProfile,
    RelativeHeuristicSample, TouchPhase, TouchPointerEvent, TouchSurfaceSpec,
};
use zb_net::{
    ClockSyncTracker, DscpClass, MuxCryptoSession, MuxEvent, SinglePortMux,
    TELEMETRY_MSG_CLOCK_SYNC_REQ,
};
use zb_proto::{
    parse_input_packet, parse_outer_header, parse_telemetry_packet, slot_payload_slice,
    write_cursor_update, write_outer_header, write_telemetry_packet, write_video_header,
    ArenaSlabPool, AudioPacketHeader, ChannelId, ColorSpace, CursorUpdateHeader, FrameTimestamp,
    NetPathType, OuterFlags, OuterHeader, PacketSlot, PixelFormat, VideoCodecType,
    VideoPacketHeader,
};

fn base_stream_config(target_addr: &str, port: u16) -> ZbStreamConfig {
    ZbStreamConfig {
        host_id: "host-studio-01".to_string(),
        target_addr: target_addr.to_string(),
        port,
        width: 1920,
        height: 1080,
        fps: 120,
        bitrate_kbps: 25_000,
        prefer_codec: ZbCodecType::Hevc,
        chroma_444: false,
        use_virtual_display: false,
        audio_enabled: true,
    }
}

/// Runs a real in-memory `Noise_IK` 1-RTT handshake to produce matched `(client_keys, host_keys)`.
fn perform_real_noise_ik_pair(
    client_keypair: &LocalDeviceKeypair,
    host_keypair: &LocalDeviceKeypair,
) -> (NoiseTransportKeys, NoiseTransportKeys) {
    let suite = preferred_cipher_suite();
    let mut init =
        NoiseIkSession::new_initiator(client_keypair, &host_keypair.x25519_public_bytes(), suite)
            .expect("noise initiator");
    let mut trust_store = InMemoryTrustStore::new();
    trust_store
        .upsert_peer(TrustedPeerRecord {
            device_id: client_keypair.device_id(),
            ed25519_public: client_keypair.ed25519_public_bytes(),
            x25519_public: client_keypair.x25519_public_bytes(),
            alias: "test-client".to_string(),
            paired_at_unix_secs: 1_700_000_000,
            unattended_allowed: true,
        })
        .expect("upsert trusted client");
    let mut resp =
        NoiseIkSession::new_responder(host_keypair, suite, &trust_store).expect("noise responder");

    let mut m1 = [0u8; 512];
    let n1 = init.write_message(&[], &mut m1).expect("write msg1");
    let mut p1 = [0u8; 128];
    resp.read_message(&m1[..n1], &mut p1).expect("read msg1");

    let mut m2 = [0u8; 512];
    let n2 = resp.write_message(&[], &mut m2).expect("write msg2");
    init.read_message(&m2[..n2], &mut p1).expect("read msg2");

    (
        init.into_transport_keys().expect("client keys"),
        resp.into_transport_keys().expect("host keys"),
    )
}

#[tokio::test]
async fn connect_host_rejects_invalid_configs_unregistered_peer_and_offline_host() {
    let runtime = ZbClientRuntime::with_config(ClientRuntimeConfig {
        handshake_probe_timeout_ms: 80,
        prefer_media_port_stepping: false,
        ..ClientRuntimeConfig::default()
    });

    // Empty host_id
    let mut cfg = base_stream_config("127.0.0.1", 47990);
    cfg.host_id.clear();
    assert!(matches!(
        runtime.connect_host(cfg, None).await,
        Err(FfiError::ConnectFailed(_))
    ));

    // Empty target_addr
    let mut cfg = base_stream_config("", 47990);
    cfg.target_addr = "   ".to_string();
    assert!(matches!(
        runtime.connect_host(cfg, None).await,
        Err(FfiError::ConnectFailed(_))
    ));

    // Zero port
    let cfg = base_stream_config("127.0.0.1", 0);
    assert!(matches!(
        runtime.connect_host(cfg, None).await,
        Err(FfiError::ConnectFailed(_))
    ));

    // Odd width (violates 4:2:0 alignment)
    let mut cfg = base_stream_config("127.0.0.1", 47990);
    cfg.width = 1921;
    assert!(matches!(
        runtime.connect_host(cfg, None).await,
        Err(FfiError::ConnectFailed(_))
    ));

    // Excessive FPS (> 240)
    let mut cfg = base_stream_config("127.0.0.1", 47990);
    cfg.fps = 360;
    assert!(matches!(
        runtime.connect_host(cfg, None).await,
        Err(FfiError::ConnectFailed(_))
    ));

    // Invalid 6-digit PIN (non-digit / wrong length)
    let cfg = base_stream_config("127.0.0.1", 47990);
    assert!(matches!(
        runtime.connect_host(cfg, Some("12AB".to_string())).await,
        Err(FfiError::ConnectFailed(_))
    ));

    // Unregistered peer X25519 key MUST fail closed (no fake key derivation!).
    let sink = UdpSocket::bind("127.0.0.1:0").await.expect("sink bind");
    let sink_port = sink.local_addr().expect("sink addr").port();
    let cfg = base_stream_config("127.0.0.1", sink_port);
    let err = runtime
        .connect_host(cfg, None)
        .await
        .expect_err("unregistered peer must be rejected");
    assert!(
        matches!(err, FfiError::ConnectFailed(ref msg) if msg.contains("unregistered peer X25519")),
        "unexpected error: {err}"
    );

    // Registered peer that is offline / unresponsive MUST fail closed on handshake timeout
    // (zero silent static ECDH downgrade!).
    let offline_host_kp = LocalDeviceKeypair::generate();
    runtime.register_peer_x25519("host-offline", offline_host_kp.x25519_public_bytes());
    let mut offline_cfg = base_stream_config("127.0.0.1", sink_port);
    offline_cfg.host_id = "host-offline".to_string();
    let timeout_err = runtime
        .connect_host(offline_cfg, None)
        .await
        .expect_err("offline host must time out and fail closed");
    assert!(
        matches!(timeout_err, FfiError::ConnectFailed(ref msg) if msg.contains("timed out")),
        "unexpected error: {timeout_err}"
    );

    assert_eq!(runtime.active_session_count(), 0);
}

#[tokio::test]
async fn connect_host_rejects_wrong_spake2_pin() {
    let host_keypair = LocalDeviceKeypair::generate();
    let client_keypair = Arc::new(LocalDeviceKeypair::generate());

    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Af41,
    )
    .expect("host mux bind");
    let host_addr = host_mux.local_addr();

    let runtime = ZbClientRuntime::with_config(ClientRuntimeConfig {
        local_keypair: Arc::clone(&client_keypair),
        handshake_probe_timeout_ms: 800,
        prefer_media_port_stepping: false,
        ..ClientRuntimeConfig::default()
    });
    runtime.register_peer_x25519("host-pin-check", host_keypair.x25519_public_bytes());

    let client_record = TrustedPeerRecord {
        device_id: client_keypair.device_id(),
        ed25519_public: client_keypair.ed25519_public_bytes(),
        x25519_public: client_keypair.x25519_public_bytes(),
        alias: "pin-client".to_string(),
        paired_at_unix_secs: 1_700_000_000,
        unattended_allowed: true,
    };
    let client_dev_id = client_keypair.device_id();

    let host_task = tokio::spawn(async move {
        let suite = preferred_cipher_suite();
        let mut trust_store = InMemoryTrustStore::new();
        trust_store.upsert_peer(client_record).expect("upsert");
        let mut responder =
            NoiseIkSession::new_responder(&host_keypair, suite, &trust_store).expect("responder");

        // Host expects PIN "654321", while client will supply wrong PIN "000000".
        let mut host_spake =
            Spake2Pairer::new_host("654321", &client_dev_id.0, b"host-pin-check")
                .expect("host spake2");

        let mut buf = [0u8; 1024];
        let (n, client_addr) = host_mux
            .socket()
            .recv_from(&mut buf)
            .await
            .expect("recv msg1");
        let (outer, body) = parse_outer_header(&buf[..n]).expect("outer");
        let mut spake_in = [0u8; 512];
        let spake_len = responder
            .read_message(body, &mut spake_in)
            .expect("noise read msg1");
        let host_spake_resp = host_spake
            .process_peer_message(&spake_in[..spake_len])
            .expect("host spake process");

        let mut resp_wire = [0u8; 1024];
        let outer_len = core::mem::size_of::<OuterHeader>();
        let resp_len = responder
            .write_message(&host_spake_resp, &mut resp_wire[outer_len..])
            .expect("noise write msg2");
        let resp_outer = OuterHeader {
            channel_type: ChannelId::Handshake as u8,
            flags: (OuterFlags::DIR_H2C | OuterFlags::URGENT).bits(),
            hdr_ext: 0,
            session_id: outer.session_id,
            packet_seq: 1,
        };
        write_outer_header(&resp_outer, &mut resp_wire[..outer_len]).expect("write outer");
        host_mux
            .send_raw(&resp_wire[..outer_len + resp_len], client_addr)
            .await
            .expect("send msg2");
    });

    let mut cfg = base_stream_config("127.0.0.1", host_addr.port());
    cfg.host_id = "host-pin-check".to_string();
    let err = runtime
        .connect_host(cfg, Some("000000".to_string()))
        .await
        .expect_err("wrong SPAKE2 PIN must be rejected");
    assert!(
        matches!(err, FfiError::ConnectFailed(ref msg) if msg.contains("SPAKE2")),
        "expected SPAKE2 error, got: {err}"
    );
    assert_eq!(runtime.active_session_count(), 0);
    host_task.await.expect("host task");
}

#[tokio::test]
async fn full_noise_ik_handshake_spake2_encrypted_media_input_telemetry_and_disconnect_release_all() {
    let host_keypair = LocalDeviceKeypair::generate();
    let client_keypair = Arc::new(LocalDeviceKeypair::generate());

    // Bind host SinglePortMux on loopback ephemeral port.
    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Af41,
    )
    .expect("host mux bind");
    let host_addr = host_mux.local_addr();

    // Configure client runtime with registered trusted host X25519 key.
    let runtime = ZbClientRuntime::with_config(ClientRuntimeConfig {
        local_keypair: Arc::clone(&client_keypair),
        handshake_probe_timeout_ms: 1500,
        prefer_media_port_stepping: false,
        ..ClientRuntimeConfig::default()
    });
    runtime.register_peer_x25519("host-noise-01", host_keypair.x25519_public_bytes());

    let client_trusted_record = TrustedPeerRecord {
        device_id: client_keypair.device_id(),
        ed25519_public: client_keypair.ed25519_public_bytes(),
        x25519_public: client_keypair.x25519_public_bytes(),
        alias: "test-client".to_string(),
        paired_at_unix_secs: 1_700_000_000,
        unattended_allowed: true,
    };
    let client_dev_id = client_keypair.device_id();

    // Spawn host responder task that completes 1-RTT Noise_IK + bidirectional SPAKE2 PIN check,
    // decrypts client 0x03 inputs, replies to 0x05 clock sync, sends encrypted 0x01 video +
    // 0x02 audio + 0x03 cursor shape, and captures the disconnect `INPUT_EV_RELEASE_ALL` frame.
    let host_task = tokio::spawn(async move {
        let suite = preferred_cipher_suite();
        let mut trust_store = InMemoryTrustStore::new();
        trust_store
            .upsert_peer(client_trusted_record)
            .expect("upsert trusted client");
        let mut responder =
            NoiseIkSession::new_responder(&host_keypair, suite, &trust_store)
                .expect("noise responder");
        let mut host_spake =
            Spake2Pairer::new_host("654321", &client_dev_id.0, b"host-noise-01")
                .expect("host spake2");

        // 1. Receive Noise_IK Message 1 carrying SPAKE2 start message.
        let mut buf = [0u8; 1024];
        let (n, client_addr) = tokio::time::timeout(
            Duration::from_secs(2),
            host_mux.socket().recv_from(&mut buf),
        )
        .await
        .expect("handshake msg1 timeout")
        .expect("handshake msg1 recv");

        let (outer, body) = parse_outer_header(&buf[..n]).expect("outer header");
        assert_eq!(outer.channel_type, ChannelId::Handshake as u8);

        let mut spake_payload = [0u8; 512];
        let spake_len = responder
            .read_message(body, &mut spake_payload)
            .expect("noise read msg1");
        assert!(spake_len > 0);

        let host_spake_reply = host_spake
            .process_peer_message(&spake_payload[..spake_len])
            .expect("host spake2 process");

        // Send Noise_IK Message 2 carrying SPAKE2 [PAKE + Confirm].
        let mut resp_wire = [0u8; 1024];
        let outer_len = core::mem::size_of::<OuterHeader>();
        let resp_len = responder
            .write_message(&host_spake_reply, &mut resp_wire[outer_len..])
            .expect("noise write msg2");
        let resp_outer = OuterHeader {
            channel_type: ChannelId::Handshake as u8,
            flags: (OuterFlags::DIR_H2C | OuterFlags::URGENT).bits(),
            hdr_ext: 0,
            session_id: outer.session_id,
            packet_seq: 1,
        };
        write_outer_header(&resp_outer, &mut resp_wire[..outer_len]).expect("write outer");
        host_mux
            .send_raw(&resp_wire[..outer_len + resp_len], client_addr)
            .await
            .expect("send msg2");

        assert!(responder.is_handshake_finished());
        let keys = responder
            .into_transport_keys()
            .expect("noise transport keys");
        let (h2c, c2h) = keys.build_ciphers().expect("build ciphers");
        let mut host_session =
            MuxCryptoSession::new(keys.session_id, true, 0, h2c, c2h, client_addr);
        let mut host_pool = ArenaSlabPool::new();
        let mut rx_slot = PacketSlot::default();

        // 2. Push encrypted 0x01 Video, 0x02 Audio, and 0x03 CursorShapeDef from Host -> Client.
        let vid_hdr = VideoPacketHeader {
            capture_ts_us: 1000,
            frame_id: 1,
            group_id: 1,
            pkt_idx: 0,
            data_cnt: 1,
            fec_cnt: 0,
            orig_len: 16,
            slice_idx: 0,
            codec_flags: 0x01, // IDR
        };
        host_mux
            .send_encrypted_from_pool(
                &mut host_pool,
                &mut host_session,
                ChannelId::VideoStream,
                false,
                client_addr,
                |dst| {
                    let h = write_video_header(&vid_hdr, dst).map_err(zb_net::MuxError::Proto)?;
                    dst[h..h + 16].fill(0xAA);
                    Ok(h + 16)
                },
            )
            .await
            .expect("send video");

        let mut audio_enc =
            LowDelayAudioCodec::new(AudioStreamConfig::default()).expect("audio codec");
        let pcm_in = vec![0.05f32; 480];
        let mut coded = [0u8; 256];
        let coded_len = audio_enc
            .encode_f32(&pcm_in, &mut coded)
            .expect("opus encode");
        host_mux
            .send_encrypted_from_pool(
                &mut host_pool,
                &mut host_session,
                ChannelId::AudioStream,
                false,
                client_addr,
                |dst| {
                    let flags = build_audio_codec_flags(AudioFrameDuration::Ms5, false, true, true);
                    let audio_hdr = AudioPacketHeader {
                        capture_ts_us: 2000,
                        frame_seq: 1,
                        payload_len: coded_len as u16,
                        codec_flags: flags,
                        red_cnt: 0,
                    };
                    pack_audio_packet(&audio_hdr, &coded[..coded_len], &[], dst)
                        .map_err(|_| zb_net::MuxError::Proto(zb_proto::ProtoError::InvalidSlot(0)))
                },
            )
            .await
            .expect("send audio");

        let raw_cursor = vec![0xFFu8; 4 * 4 * 4];
        let cursor_def =
            compress_cursor_shape(CursorPixelFormat::Rgba8888Premul, 4, 4, 1, 1, &raw_cursor)
                .expect("compress cursor");
        let shape_bytes = encode_cursor_shape_def_frame(&cursor_def).expect("encode cursor def");
        let cur_hdr = CursorUpdateHeader {
            host_ts_us: 3000,
            cursor_seq: 1,
            cursor_hash: 0x4242,
            flags: 0x01,
            reserved: 0,
        };
        host_mux
            .send_encrypted_from_pool(
                &mut host_pool,
                &mut host_session,
                ChannelId::RealtimeInput,
                true,
                client_addr,
                |dst| {
                    let h = write_cursor_update(&cur_hdr, dst).map_err(zb_net::MuxError::Proto)?;
                    dst[h..h + shape_bytes.len()].copy_from_slice(&shape_bytes);
                    Ok(h + shape_bytes.len())
                },
            )
            .await
            .expect("send cursor");

        // 3. Receive client SPAKE2 confirm + encrypted 0x03 inputs & 0x05 telemetry until
        //    disconnect anti-stuck-key `INPUT_EV_RELEASE_ALL` arrives.
        let mut received_events = Vec::new();
        let mut saw_client_spake_confirm = false;
        let mut saw_release_all_flag = false;
        let mut saw_release_all_sentinel = false;
        let mut saw_key_up_for_w = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let recv_res = tokio::time::timeout(
                Duration::from_millis(300),
                host_mux.recv_dispatch_slot(&mut rx_slot, Some(&mut host_session)),
            )
            .await;

            match recv_res {
                Ok(Ok(MuxEvent::Handshake { payload_len, .. })) => {
                    let payload = &slot_payload_slice(&rx_slot).expect("payload")[..payload_len];
                    if !saw_client_spake_confirm && !payload.is_empty() {
                        let _ = host_spake
                            .process_peer_message(payload)
                            .expect("host verify client SPAKE2 confirm");
                        let _ = host_spake
                            .finalize_shared_key()
                            .expect("host finalize SPAKE2 key");
                        saw_client_spake_confirm = true;
                    }
                }
                Ok(Ok(MuxEvent::EncryptedData {
                    channel,
                    payload_len,
                    ..
                })) => {
                    let payload = &slot_payload_slice(&rx_slot).expect("payload")[..payload_len];
                    match channel {
                        ChannelId::RealtimeInput => {
                            let (hdr, iter, _) =
                                parse_input_packet(payload).expect("parse 0x03 input");
                            if (hdr.flags & INPUT_HEADER_FLAG_RELEASE_ALL) != 0 {
                                saw_release_all_flag = true;
                            }
                            for entry in iter {
                                if entry.ev_type == INPUT_EV_RELEASE_ALL {
                                    saw_release_all_sentinel = true;
                                } else if entry.ev_type == INPUT_EV_KEY
                                    && entry.code_or_aux == 0x1A
                                    && entry.x_or_dx == 0
                                {
                                    saw_key_up_for_w = true;
                                }
                                if let Some(ev) = decode_zb_input_entry(&entry) {
                                    received_events.push(ev);
                                }
                            }
                            if saw_release_all_flag && saw_release_all_sentinel {
                                break;
                            }
                        }
                        ChannelId::ProbeHeartbeat => {
                            if let Ok((req, _)) = parse_telemetry_packet(payload) {
                                if req.msg_kind == TELEMETRY_MSG_CLOCK_SYNC_REQ {
                                    let resp = ClockSyncTracker::build_sync_response(
                                        &req,
                                        req.t1_send_us + 800,
                                        req.t1_send_us + 1000,
                                    );
                                    let _ = host_mux
                                        .send_encrypted_from_pool(
                                            &mut host_pool,
                                            &mut host_session,
                                            ChannelId::ProbeHeartbeat,
                                            false,
                                            client_addr,
                                            |dst| {
                                                write_telemetry_packet(&resp, dst)
                                                    .map_err(zb_net::MuxError::Proto)
                                            },
                                        )
                                        .await;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => continue,
            }
        }

        (
            received_events,
            saw_client_spake_confirm,
            saw_release_all_flag,
            saw_release_all_sentinel,
            saw_key_up_for_w,
        )
    });

    // Connect client session with matching 6-digit SPAKE2 PIN.
    let mut cfg = base_stream_config("127.0.0.1", host_addr.port());
    cfg.host_id = "host-noise-01".to_string();
    let sid = runtime
        .connect_host(cfg, Some("654321".to_string()))
        .await
        .expect("connect_host");
    assert_eq!(sid, 1);

    // Attach a non-null mock native surface handle so incoming frames present cleanly.
    let mut dummy_metal_layer: u64 = 0xCAFE_BABE;
    let surface_ptr = (&mut dummy_metal_layer as *mut u64).cast::<c_void>();
    runtime
        .attach_native_surface(sid, surface_ptr)
        .expect("attach surface");

    // Push Key-Down ('W' = HID 0x1A) without releasing it + MouseRel + Gamepad.
    runtime
        .push_input_event(
            sid,
            ZbInputEvent::Key {
                hid_scancode: 0x1A,
                pressed: true,
                modifiers: 0x02,
            },
        )
        .expect("push key down");
    runtime
        .push_input_event(sid, ZbInputEvent::MouseRel { dx: 12, dy: -7 })
        .expect("push mouse rel");
    runtime
        .push_input_event(
            sid,
            ZbInputEvent::Gamepad {
                slot_index: 0,
                buttons: 0x0015,
                lt: 0x8000,
                rt: 0x4000,
                lx: 1200,
                ly: -3400,
                rx: 500,
                ry: -500,
            },
        )
        .expect("push gamepad");

    tokio::time::sleep(Duration::from_millis(120)).await;

    let info = runtime.get_session_info(sid).expect("session info");
    assert!(info.noise_handshake_completed);
    assert!(info.spake2_initiated);
    assert!(info.zero_reorder_delay);
    assert_eq!(info.metrics.link_badge, ZbLinkBadge::LanDirect);
    assert!(info.surface.is_attached());
    assert!(info.surface.presented_frames >= 1);
    assert_eq!(runtime.cached_cursor_shape_count(sid).unwrap(), 1);

    // Disconnect while 'W' is still held -> must emit encrypted anti-stuck-key RELEASE_ALL.
    runtime.disconnect_host(sid).expect("disconnect_host");
    assert_eq!(runtime.active_session_count(), 0);
    assert!(matches!(
        runtime.get_session_metrics(sid),
        Err(FfiError::SessionNotFound(_))
    ));
    assert!(matches!(
        runtime.push_input_event(sid, ZbInputEvent::MouseRel { dx: 1, dy: 1 }),
        Err(FfiError::SessionNotFound(_))
    ));

    let (events, saw_spake_confirm, saw_flag, saw_sentinel, saw_w_up) =
        host_task.await.expect("host task join");
    assert!(saw_spake_confirm, "host must verify client SPAKE2 confirm");
    assert!(
        events.len() >= 3,
        "expected >=3 decoded input events, got {}",
        events.len()
    );
    assert!(saw_flag, "host must receive INPUT_HEADER_FLAG_RELEASE_ALL");
    assert!(saw_sentinel, "host must receive INPUT_EV_RELEASE_ALL");
    assert!(
        saw_w_up,
        "host must receive explicit Key-Up for held HID 0x1A ('W') on disconnect"
    );
}

#[tokio::test]
async fn native_surface_binding_rejects_null_supports_hotswap_and_enforces_depth_1() {
    let sink = UdpSocket::bind("127.0.0.1:0").await.expect("sink bind");
    let sink_port = sink.local_addr().expect("sink addr").port();

    let client_kp = Arc::new(LocalDeviceKeypair::generate());
    let host_kp = LocalDeviceKeypair::generate();
    let (client_keys, _) = perform_real_noise_ik_pair(&client_kp, &host_kp);

    let runtime = ZbClientRuntime::with_config(ClientRuntimeConfig {
        local_keypair: client_kp,
        prefer_media_port_stepping: false,
        ..ClientRuntimeConfig::default()
    });

    let sid = runtime
        .connect_host_with_keys(
            base_stream_config("127.0.0.1", sink_port),
            None,
            client_keys,
        )
        .await
        .expect("connect_host_with_keys");

    // Null pointer MUST fail with InvalidSurfaceHandle.
    assert!(matches!(
        runtime.attach_native_surface(sid, core::ptr::null_mut()),
        Err(FfiError::InvalidSurfaceHandle)
    ));

    // Attach valid pointer #1.
    let mut handle1: usize = 0x1111;
    let ptr1 = (&mut handle1 as *mut usize).cast::<c_void>();
    runtime
        .attach_native_surface(sid, ptr1)
        .expect("attach ptr1");
    let snap1 = runtime.get_session_info(sid).expect("info").surface;
    assert_eq!(snap1.handle_addr, ptr1 as usize);
    assert_eq!(snap1.generation, 1);

    // Hot-swap to valid pointer #2.
    let mut handle2: usize = 0x2222;
    let ptr2 = (&mut handle2 as *mut usize).cast::<c_void>();
    runtime
        .attach_native_surface(sid, ptr2)
        .expect("hotswap ptr2");
    let snap2 = runtime.get_session_info(sid).expect("info").surface;
    assert_eq!(snap2.handle_addr, ptr2 as usize);
    assert_eq!(snap2.generation, 2);

    // Detach cleanly.
    runtime.detach_native_surface(sid).expect("detach");
    let snap3 = runtime.get_session_info(sid).expect("info").surface;
    assert!(!snap3.is_attached());
    assert_eq!(snap3.generation, 3);

    runtime.disconnect_host(sid).expect("disconnect");

    // Verify ZeroCopyPresentPipeline enforces strict Depth <= 1 (drop-oldest / keep-newest).
    let binding = Arc::new(SurfaceHandleBinding::new(2560, 1440));
    assert_eq!(binding.snapshot().kind, NativeSurfaceKind::current_platform());
    binding.attach(ptr1).expect("attach");
    let mut pipeline = ZeroCopyPresentPipeline::new(Arc::clone(&binding));
    assert_eq!(pipeline.max_depth(), 1);

    for frame_id in 1..=5u32 {
        let evicted = pipeline.submit_decoded_frame(ZeroCopyFrameDescriptor {
            frame_id,
            width: 2560,
            height: 1440,
            codec: VideoCodecType::Hevc,
            pixel_format: PixelFormat::Nv12,
            color_space: ColorSpace::Bt709Limited,
            timestamp: FrameTimestamp {
                capture_start_us: u64::from(frame_id) * 8000,
                capture_done_us: u64::from(frame_id) * 8000 + 400,
                encode_done_us: u64::from(frame_id) * 8000 + 1500,
                frame_seq: u64::from(frame_id),
            },
            slice_count: 4,
            is_idr: frame_id == 1,
            payload_bytes: 12_000,
        });
        assert_eq!(evicted, frame_id > 1);
    }

    let (presented_frame, was_presented) = pipeline.present_latest().expect("latest frame");
    assert!(was_presented);
    assert_eq!(presented_frame.frame_id, 5);
    assert!(pipeline.present_latest().is_none());
    assert_eq!(pipeline.queue_stats().dropped_stale_frames, 4);
}

#[test]
fn lock_free_spsc_input_fifo_order_queue_full_and_anti_stuck_key_preservation() {
    let ack_hash = Arc::new(AtomicU16::new(0x1234));
    let sent_total = Arc::new(AtomicU64::new(0));
    let (producer, mut consumer) = create_session_input_pipe(ack_hash, sent_total);

    assert_eq!(producer.capacity(), INPUT_SPSC_CAPACITY);

    // Slot 0: push Key-Down ('W' = HID 0x1A) -> must record held key.
    producer
        .try_push(ZbInputEvent::Key {
            hid_scancode: 0x1A,
            pressed: true,
            modifiers: 0,
        })
        .expect("push key down");
    assert!(producer.snapshot_pressed_keys().is_pressed(0x1A));

    // Fill remaining 511 slots with sequential mouse deltas.
    for i in 1..INPUT_SPSC_CAPACITY {
        producer
            .try_push(ZbInputEvent::MouseRel {
                dx: i as i16,
                dy: -(i as i16),
            })
            .expect("push within capacity");
    }
    assert_eq!(producer.pending_len(), INPUT_SPSC_CAPACITY);

    // 513th push: Key-Up ('W' = HID 0x1A) dropped due to InputQueueFull -> MUST NOT clear
    // held-key bitset so `release_all_keys()` will still release 'W'!
    assert!(matches!(
        producer.try_push(ZbInputEvent::Key {
            hid_scancode: 0x1A,
            pressed: false,
            modifiers: 0,
        }),
        Err(FfiError::InputQueueFull)
    ));
    assert_eq!(producer.dropped_full_total(), 1);
    assert!(
        producer.snapshot_pressed_keys().is_pressed(0x1A),
        "dropped Key-Up on full queue must NOT clear held key bitset"
    );

    // Confirm `take_pressed_state_for_release()` still returns 0x1A for anti-stuck-key recovery.
    let (held_for_release, _) = producer.take_pressed_state_for_release();
    assert!(held_for_release.is_pressed(0x1A));

    // Drain all 512 events via wire encoding and verify strict FIFO ordering.
    let mut decoded_count = 0usize;
    let mut wire_buf = [0u8; 512];
    while let Some((written, batch_cnt)) = consumer
        .encode_next_batch(42_000, &mut wire_buf)
        .expect("encode batch")
    {
        let (hdr, iter, _) = parse_input_packet(&wire_buf[..written]).expect("parse wire batch");
        assert_eq!(hdr.event_count as usize, batch_cnt);
        assert_eq!(hdr.ack_cursor_hash, 0x1234);
        for entry in iter {
            let ev = decode_zb_input_entry(&entry).expect("decode entry");
            if decoded_count == 0 {
                assert!(matches!(
                    ev,
                    ZbInputEvent::Key {
                        hid_scancode: 0x1A,
                        pressed: true,
                        ..
                    }
                ));
            } else {
                match ev {
                    ZbInputEvent::MouseRel { dx, dy } => {
                        assert_eq!(dx, decoded_count as i16);
                        assert_eq!(dy, -(decoded_count as i16));
                    }
                    other => panic!("unexpected event variant at {decoded_count}: {other:?}"),
                }
            }
            decoded_count += 1;
        }
    }
    assert_eq!(decoded_count, INPUT_SPSC_CAPACITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn high_frequency_spsc_input_and_touch_hud_stream_encrypted_0x03_datagrams() {
    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Af41,
    )
    .expect("host mux");
    let host_addr = host_mux.local_addr();

    let host_keypair = LocalDeviceKeypair::generate();
    let client_keypair = Arc::new(LocalDeviceKeypair::generate());
    let (client_keys, host_keys) = perform_real_noise_ik_pair(&client_keypair, &host_keypair);

    let runtime = Arc::new(ZbClientRuntime::with_config(ClientRuntimeConfig {
        local_keypair: client_keypair,
        prefer_media_port_stepping: false,
        ..ClientRuntimeConfig::default()
    }));
    let sid = runtime
        .connect_host_with_keys(
            base_stream_config("127.0.0.1", host_addr.port()),
            None,
            client_keys,
        )
        .await
        .expect("connect_host_with_keys");

    // Load FPS HUD preset & verify RelativeMouseHeuristic integration.
    let surface_spec = TouchSurfaceSpec::new(2400.0, 1080.0, 3.0);
    runtime
        .load_session_hud(sid, HudLayoutProfile::preset_fps_shooter(), surface_spec)
        .expect("load HUD");
    let eval = runtime
        .evaluate_relative_mouse(
            sid,
            RelativeHeuristicSample {
                now_ms: 100,
                cursor_visible: false,
                clip_rect_size: Some((1, 1)),
                clip_locked_to_window: true,
                cursor_pos: (960, 540),
                window_center: (960, 540),
                had_remote_mouse_input: true,
            },
        )
        .expect("relative mouse eval");
    assert!(eval.signals.meets_trigger());

    let (h2c, c2h) = host_keys.build_ciphers().expect("ciphers");
    let mut host_session = MuxCryptoSession::new(
        host_keys.session_id,
        true,
        0,
        h2c,
        c2h,
        runtime.get_session_info(sid).expect("info").local_addr,
    );

    // Spawn host collector task verifying 1,000 sequential encrypted MouseRel events arrive in FIFO.
    let total_events = 1_000usize;
    let collector = tokio::spawn(async move {
        let mut rx_slot = PacketSlot::default();
        let mut seq_seen = Vec::with_capacity(total_events);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while seq_seen.len() < total_events && tokio::time::Instant::now() < deadline {
            if let Ok(Ok(MuxEvent::EncryptedData {
                channel: ChannelId::RealtimeInput,
                payload_len,
                ..
            })) = tokio::time::timeout(
                Duration::from_millis(200),
                host_mux.recv_dispatch_slot(&mut rx_slot, Some(&mut host_session)),
            )
            .await
            {
                let payload = &slot_payload_slice(&rx_slot).expect("payload")[..payload_len];
                if let Ok((_, iter, _)) = parse_input_packet(payload) {
                    for entry in iter {
                        if let Some(ZbInputEvent::MouseRel { dx, .. }) =
                            decode_zb_input_entry(&entry)
                        {
                            seq_seen.push(dx);
                        }
                    }
                }
            }
        }
        seq_seen
    });

    // High-frequency push from a dedicated blocking OS producer thread awaited via `spawn_blocking`
    // so Tokio worker threads keep draining SPSC concurrently.
    let producer = runtime.session_input_producer(sid).expect("producer");
    tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        for i in 0..total_events {
            loop {
                match producer.try_push(ZbInputEvent::MouseRel {
                    dx: i as i16,
                    dy: 0,
                }) {
                    Ok(()) => break,
                    Err(FfiError::InputQueueFull) => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "SPSC consumer stalled at event {i}/{total_events}"
                        );
                        std::thread::yield_now();
                    }
                    Err(e) => panic!("unexpected push err: {e}"),
                }
            }
        }
    })
    .await
    .expect("producer task");

    // Also inject a touch event through TouchArbitrator + HudRuntimeEngine.
    let _ = runtime
        .process_touch_event(
            sid,
            TouchPointerEvent {
                pointer_id: 1,
                x_px: 1200.0,
                y_px: 540.0,
                phase: TouchPhase::Down,
                timestamp_ms: 10,
            },
        )
        .expect("process touch");

    let seen = collector.await.expect("collector");
    assert_eq!(seen.len(), total_events);
    for (idx, val) in seen.iter().enumerate() {
        assert_eq!(*val, idx as i16, "FIFO order violated at index {idx}");
    }

    runtime.disconnect_host(sid).expect("disconnect");
}

#[test]
fn path_classification_and_wan_link_badge_mapping() {
    assert_eq!(
        classify_net_path(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))),
        NetPathType::LanDirect
    );
    assert_eq!(
        classify_net_path(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42))),
        NetPathType::WanStunConeP2p
    );
    assert_eq!(
        classify_net_path("2001:db8::1".parse::<IpAddr>().expect("ipv6")),
        NetPathType::WanIpv6Direct
    );
    assert_eq!(
        ZbLinkBadge::from(NetPathType::LanDirect),
        ZbLinkBadge::LanDirect
    );
    assert_eq!(
        ZbLinkBadge::from(NetPathType::WanIpv6Direct),
        ZbLinkBadge::Ipv6P2p
    );
    assert_eq!(
        ZbLinkBadge::from(NetPathType::WanSymmetricP2p),
        ZbLinkBadge::NatPunchP2p
    );
    assert_eq!(
        ZbLinkBadge::from(NetPathType::WanRelayFallback),
        ZbLinkBadge::RelayFallback
    );
}

#[cfg(unix)]
#[tokio::test]
async fn local_binary_ipc_client_matches_zb_daemon_wire_protocol_and_rejects_malformed_frames() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use zb_ffi::{
        DaemonHostConfig, DaemonStatusSnapshot, DaemonTelemetrySnapshot, IpcClientError,
        LocalDaemonIpcClient, SessionDecisionAck, SessionDecisionPayload, UiDetachAck,
        UiDetachPayload, IPC_FLAG_ACK, IPC_HEADER_BYTES, IPC_PING_PAYLOAD_BYTES,
    };
    use zb_proto::{
        parse_ipc_header, write_ipc_frame, DeviceCode9, DeviceId, IpcMsgType, ProtoError,
        ZbIpcHeader, IPC_MAX_PAYLOAD_BYTES,
    };

    let sock_path = std::env::temp_dir().join(format!(
        "zb-ffi-ipc-test-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&sock_path);

    let listener = UnixListener::bind(&sock_path).expect("bind UDS");

    // Emulate exact `crates/zb-daemon/src/imp/ipc_server.rs` dispatch semantics on one persistent
    // UDS connection (7 consecutive RPCs) to guarantee byte-for-byte wire compatibility and zero
    // stale ACK bytes on the stream.
    let server_task = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept");
        let mut status = DaemonStatusSnapshot {
            device_id: DeviceId([0x42u8; 16]),
            device_code: Some(DeviceCode9(394_817_265)),
            current_pin: "847291".to_string(),
            active_sessions: 0,
            lan_only_offline: false,
            signal_connected: true,
        };
        let mut latest_telemetry = DaemonTelemetrySnapshot::default();

        for _ in 0..8 {
            let mut hdr_buf = [0u8; IPC_HEADER_BYTES];
            conn.read_exact(&mut hdr_buf).await.expect("read hdr");
            let (hdr, _) = parse_ipc_header(&hdr_buf).expect("parse hdr");
            let mut payload = vec![0u8; hdr.payload_len as usize];
            if !payload.is_empty() {
                conn.read_exact(&mut payload).await.expect("read payload");
            }

            let mut out = [0u8; 256];
            if hdr.msg_type == IpcMsgType::Ping as u16 {
                assert_eq!(payload.len(), IPC_PING_PAYLOAD_BYTES);
                let resp = ZbIpcHeader::new(
                    IpcMsgType::Ping,
                    hdr.seq_id,
                    payload.len() as u32,
                    IPC_FLAG_ACK,
                );
                let n = write_ipc_frame(&resp, &payload, &mut out).expect("write ping");
                conn.write_all(&out[..n]).await.expect("send ping");
            } else if hdr.msg_type == IpcMsgType::GetStatusReq as u16 {
                let body = status.encode().expect("encode status");
                let resp = ZbIpcHeader::new(
                    IpcMsgType::StatusSnapshot,
                    hdr.seq_id,
                    body.len() as u32,
                    IPC_FLAG_ACK,
                );
                let n = write_ipc_frame(&resp, &body, &mut out).expect("write status");
                conn.write_all(&out[..n]).await.expect("send status");
            } else if hdr.msg_type == IpcMsgType::StartHostCtrl as u16 {
                let cfg = DaemonHostConfig::decode(&payload).expect("decode host config");
                assert_eq!(cfg.listen_port, 47990);
                assert_eq!(cfg.max_bitrate_kbps, 60_000);
                assert!(cfg.allow_unattended);
                status.lan_only_offline = cfg.lan_only_offline;
                let body = status.encode().expect("encode updated status");
                let resp = ZbIpcHeader::new(
                    IpcMsgType::StatusSnapshot,
                    hdr.seq_id,
                    body.len() as u32,
                    IPC_FLAG_ACK,
                );
                let n = write_ipc_frame(&resp, &body, &mut out).expect("write updated status");
                conn.write_all(&out[..n]).await.expect("send updated status");
            } else if hdr.msg_type == IpcMsgType::SessionDecision as u16 {
                let dec = SessionDecisionPayload::decode(&payload).expect("decode decision");
                assert_eq!(dec.session_id, 77);
                assert!(dec.accepted);
                assert!(dec.enable_privacy_screen);
                status.active_sessions = 1;
                let ack = SessionDecisionAck {
                    session_id: dec.session_id,
                    active_sessions: status.active_sessions,
                }
                .encode();
                let resp = ZbIpcHeader::new(
                    IpcMsgType::SessionDecision,
                    hdr.seq_id,
                    ack.len() as u32,
                    IPC_FLAG_ACK,
                );
                let n = write_ipc_frame(&resp, &ack, &mut out).expect("write decision ack");
                conn.write_all(&out[..n]).await.expect("send decision ack");
            } else if hdr.msg_type == IpcMsgType::MetricsPush as u16 {
                if !payload.is_empty() {
                    latest_telemetry =
                        DaemonTelemetrySnapshot::decode(&payload).expect("decode telemetry");
                }
                let ack = latest_telemetry.encode();
                let resp = ZbIpcHeader::new(
                    IpcMsgType::MetricsPush,
                    hdr.seq_id,
                    ack.len() as u32,
                    IPC_FLAG_ACK,
                );
                let n = write_ipc_frame(&resp, &ack, &mut out).expect("write metrics ack");
                conn.write_all(&out[..n]).await.expect("send metrics ack");
            } else if hdr.msg_type == IpcMsgType::UiDetach as u16 {
                let msg = UiDetachPayload::decode(&payload).expect("decode ui detach");
                assert_eq!(msg.ui_pid, 4321);
                let ack = UiDetachAck {
                    effective_deadline_ms: msg.exit_deadline_ms.min(1000),
                    active_sessions: status.active_sessions,
                }
                .encode();
                let resp = ZbIpcHeader::new(
                    IpcMsgType::UiDetach,
                    hdr.seq_id,
                    ack.len() as u32,
                    IPC_FLAG_ACK,
                );
                let n = write_ipc_frame(&resp, &ack, &mut out).expect("write ui detach ack");
                conn.write_all(&out[..n]).await.expect("send ui detach ack");
            } else {
                panic!("unexpected msg_type: {:#06x}", hdr.msg_type);
            }
        }

        // Connection #2: malformed magic rejection test.
        let (mut bad_magic_conn, _) = listener.accept().await.expect("accept bad magic");
        let mut req_buf = [0u8; IPC_HEADER_BYTES + IPC_PING_PAYLOAD_BYTES];
        bad_magic_conn
            .read_exact(&mut req_buf)
            .await
            .expect("read ping req");
        let mut corrupt = [0u8; IPC_HEADER_BYTES];
        corrupt[0..2].copy_from_slice(&0xDEADu16.to_le_bytes());
        corrupt[2] = zb_proto::IPC_VERSION;
        bad_magic_conn
            .write_all(&corrupt)
            .await
            .expect("write bad magic");

        // Connection #3: oversized payload (> 1 MiB) rejection test.
        let (mut oversize_conn, _) = listener.accept().await.expect("accept oversize");
        let mut hdr_only = [0u8; IPC_HEADER_BYTES];
        oversize_conn
            .read_exact(&mut hdr_only)
            .await
            .expect("read status req");
        let mut big = [0u8; IPC_HEADER_BYTES];
        big[0..2].copy_from_slice(&zb_proto::IPC_MAGIC.to_le_bytes());
        big[2] = zb_proto::IPC_VERSION;
        big[4..6].copy_from_slice(&(IpcMsgType::StatusSnapshot as u16).to_le_bytes());
        big[12..16].copy_from_slice(&(IPC_MAX_PAYLOAD_BYTES + 1).to_le_bytes());
        oversize_conn
            .write_all(&big)
            .await
            .expect("write oversize hdr");
    });

    // Execute 7 consecutive RPCs on the SAME connection to verify zero framing drift / stale ACK.
    let mut client = LocalDaemonIpcClient::connect_unix(&sock_path)
        .await
        .expect("connect UDS");

    let echoed_ts = client.ping(123_456_789).await.expect("ping #1");
    assert_eq!(echoed_ts, 123_456_789);

    let status = client.get_status().await.expect("get_status");
    assert_eq!(status.device_id, DeviceId([0x42u8; 16]));
    assert_eq!(status.device_code, Some(DeviceCode9(394_817_265)));
    assert_eq!(status.current_pin, "847291");
    assert_eq!(status.active_sessions, 0);
    assert!(!status.lan_only_offline);
    assert!(status.signal_connected);

    let updated = client
        .start_host_ctrl(DaemonHostConfig {
            listen_port: 47990,
            max_bitrate_kbps: 60_000,
            allow_unattended: true,
            lan_only_offline: true,
        })
        .await
        .expect("start_host_ctrl");
    assert!(updated.lan_only_offline);

    let dec_ack = client
        .send_session_decision(SessionDecisionPayload {
            session_id: 77,
            accepted: true,
            enable_privacy_screen: true,
        })
        .await
        .expect("session decision");
    assert_eq!(dec_ack.session_id, 77);
    assert_eq!(dec_ack.active_sessions, 1);

    let metrics_in = DaemonTelemetrySnapshot {
        rtt_us: 1400,
        encode_us: 1200,
        decode_us: 1100,
        bitrate_kbps: 28_500,
        fps_x10: 1200,
        loss_permille: 0,
        path_tier: 0,
        idle_0fps: 0,
        privacy_active: 1,
        reserved0: 0,
        timestamp_us: 999_000,
    };
    let metrics_ack = client
        .push_metrics(metrics_in)
        .await
        .expect("push_metrics");
    assert_eq!(metrics_ack, metrics_in);

    let queried_metrics = client.query_metrics().await.expect("query_metrics");
    assert_eq!(queried_metrics, metrics_in);

    let detach_ack = client.send_ui_detach(4321, 1500).await.expect("ui detach");
    assert_eq!(detach_ack.effective_deadline_ms, 1000);
    assert_eq!(detach_ack.active_sessions, 1);

    // Final Ping on the SAME stream proves SessionDecision / UiDetach ACKs were completely read.
    let echoed_ts2 = client.ping(987_654_321).await.expect("ping #2");
    assert_eq!(echoed_ts2, 987_654_321);
    drop(client);

    // Verify invalid magic rejection.
    let mut c2 = LocalDaemonIpcClient::connect_unix(&sock_path)
        .await
        .expect("connect c2");
    assert!(matches!(
        c2.ping(1).await,
        Err(IpcClientError::Protocol(ProtoError::InvalidMagic(0xDEAD)))
    ));
    drop(c2);

    // Verify oversized payload (> 1 MiB) rejection BEFORE allocation.
    let mut c3 = LocalDaemonIpcClient::connect_unix(&sock_path)
        .await
        .expect("connect c3");
    assert!(matches!(
        c3.get_status().await,
        Err(IpcClientError::Protocol(ProtoError::PayloadTooLarge { .. }))
    ));
    drop(c3);

    server_task.await.expect("server task");
    let _ = std::fs::remove_file(&sock_path);
}

#[cfg(feature = "c-abi")]
#[tokio::test]
async fn c_abi_null_pointer_defense_clamping_and_full_session_lifecycle() {
    use zb_ffi::{
        zb_attach_surface, zb_ffi_attach_native_window, zb_ffi_detach_native_window,
        zb_ffi_disconnect_host, zb_ffi_get_session_metrics, zb_ffi_runtime_create,
        zb_ffi_runtime_destroy, zb_push_input_packet, ZbCInputPacket, ZbCSessionMetrics,
        ZbFfiRuntimeHandle, ZB_C_INPUT_GAMEPAD, ZB_C_INPUT_KEY, ZB_C_INPUT_MOUSE_ABS,
        ZB_C_INPUT_MOUSE_BUTTON, ZB_C_INPUT_MOUSE_REL, ZB_C_INPUT_MOUSE_WHEEL,
        ZB_FFI_ERR_INVALID_ARG, ZB_FFI_ERR_INVALID_SURFACE, ZB_FFI_ERR_NULL_PTR,
        ZB_FFI_ERR_SESSION_NOT_FOUND, ZB_FFI_OK,
    };

    // 1. Verify clamping prevents wrap-around overflow when converting out-of-range i32 to i16.
    let overflow_rel = ZbCInputPacket {
        kind: ZB_C_INPUT_MOUSE_REL,
        x_or_dx: 100_000,
        y_or_dy: -100_000,
        ..Default::default()
    };
    let ev = ZbInputEvent::try_from(&overflow_rel).expect("clamped conversion");
    assert!(matches!(
        ev,
        ZbInputEvent::MouseRel {
            dx: i16::MAX,
            dy: i16::MIN
        }
    ));

    // 2. Null-pointer defense across all C ABI entry points.
    // SAFETY: Explicitly testing null-pointer validation paths in `extern "C"` functions.
    unsafe {
        zb_ffi_runtime_destroy(core::ptr::null_mut());
        assert_eq!(
            zb_ffi_attach_native_window(core::ptr::null_mut(), 1, core::ptr::null_mut()),
            ZB_FFI_ERR_NULL_PTR
        );
        assert_eq!(
            zb_attach_surface(core::ptr::null_mut(), 1, core::ptr::null_mut()),
            ZB_FFI_ERR_NULL_PTR
        );
        assert_eq!(
            zb_ffi_detach_native_window(core::ptr::null_mut(), 1),
            ZB_FFI_ERR_NULL_PTR
        );
        assert_eq!(
            zb_push_input_packet(core::ptr::null_mut(), 1, core::ptr::null()),
            ZB_FFI_ERR_NULL_PTR
        );
        assert_eq!(
            zb_ffi_get_session_metrics(core::ptr::null_mut(), 1, core::ptr::null_mut()),
            ZB_FFI_ERR_NULL_PTR
        );
        assert_eq!(
            zb_ffi_disconnect_host(core::ptr::null_mut(), 1),
            ZB_FFI_ERR_NULL_PTR
        );
    }

    // Create & destroy standalone runtime handle via C ABI.
    let standalone = zb_ffi_runtime_create();
    assert!(!standalone.is_null());
    // SAFETY: `standalone` was just returned by `zb_ffi_runtime_create`.
    unsafe {
        assert_eq!(
            zb_ffi_disconnect_host(standalone, 999),
            ZB_FFI_ERR_SESSION_NOT_FOUND
        );
        zb_ffi_runtime_destroy(standalone);
    }

    // 3. Full C ABI closed loop against a live session initialized with real Noise_IK keys.
    let sink = UdpSocket::bind("127.0.0.1:0").await.expect("sink");
    let sink_port = sink.local_addr().expect("addr").port();
    let client_kp = Arc::new(LocalDeviceKeypair::generate());
    let host_kp = LocalDeviceKeypair::generate();
    let (client_keys, _) = perform_real_noise_ik_pair(&client_kp, &host_kp);

    let runtime = Arc::new(ZbClientRuntime::with_config(ClientRuntimeConfig {
        local_keypair: client_kp,
        prefer_media_port_stepping: false,
        ..ClientRuntimeConfig::default()
    }));
    let sid = runtime
        .connect_host_with_keys(
            base_stream_config("127.0.0.1", sink_port),
            None,
            client_keys,
        )
        .await
        .expect("connect_host_with_keys");

    let handle_ptr = ZbFfiRuntimeHandle::from_arc(Arc::clone(&runtime));
    let mut native_layer: usize = 0xDEAD_BEEF;
    let layer_ptr = (&mut native_layer as *mut usize).cast::<c_void>();

    // SAFETY: `handle_ptr`, `layer_ptr`, `pkt`, and `metrics` are valid stack/heap pointers for
    // the duration of each synchronous C ABI call, and `handle_ptr` is destroyed exactly once.
    unsafe {
        assert_eq!(
            zb_attach_surface(handle_ptr, sid, core::ptr::null_mut()),
            ZB_FFI_ERR_INVALID_SURFACE
        );
        assert_eq!(zb_attach_surface(handle_ptr, sid, layer_ptr), ZB_FFI_OK);

        let packets = [
            ZbCInputPacket {
                kind: ZB_C_INPUT_MOUSE_ABS,
                x_or_dx: 32768,
                y_or_dy: 32768,
                ..Default::default()
            },
            ZbCInputPacket {
                kind: ZB_C_INPUT_MOUSE_REL,
                x_or_dx: 5,
                y_or_dy: -3,
                ..Default::default()
            },
            ZbCInputPacket {
                kind: ZB_C_INPUT_MOUSE_BUTTON,
                slot_or_button: 0,
                pressed: 1,
                ..Default::default()
            },
            ZbCInputPacket {
                kind: ZB_C_INPUT_MOUSE_WHEEL,
                x_or_dx: 0,
                y_or_dy: 120,
                ..Default::default()
            },
            ZbCInputPacket {
                kind: ZB_C_INPUT_KEY,
                pressed: 1,
                modifiers: 0x01,
                code_or_buttons: 0x04,
                ..Default::default()
            },
            ZbCInputPacket {
                kind: ZB_C_INPUT_GAMEPAD,
                slot_or_button: 0,
                code_or_buttons: 0x0101,
                lt: 65535,
                rt: 32768,
                x_or_dx: 1000,
                y_or_dy: -1000,
                rx: 500,
                ry: -500,
                ..Default::default()
            },
        ];
        for pkt in &packets {
            assert_eq!(zb_push_input_packet(handle_ptr, sid, pkt), ZB_FFI_OK);
        }

        let invalid_pkt = ZbCInputPacket {
            kind: 99,
            ..Default::default()
        };
        assert_eq!(
            zb_push_input_packet(handle_ptr, sid, &invalid_pkt),
            ZB_FFI_ERR_INVALID_ARG
        );

        let mut metrics = ZbCSessionMetrics {
            session_id: 0,
            link_badge: 255,
            reserved: [0; 3],
            rtt_ms: -1.0,
            pipeline_latency_ms: -1.0,
            fps: -1.0,
            bitrate_kbps: 0,
            packet_loss_pct: -1.0,
        };
        assert_eq!(
            zb_ffi_get_session_metrics(handle_ptr, sid, &mut metrics),
            ZB_FFI_OK
        );
        assert_eq!(metrics.session_id, sid);
        assert_eq!(metrics.link_badge, ZbLinkBadge::LanDirect as u8);
        assert_eq!(metrics.bitrate_kbps, 25_000);

        assert_eq!(zb_ffi_detach_native_window(handle_ptr, sid), ZB_FFI_OK);
        assert_eq!(zb_ffi_disconnect_host(handle_ptr, sid), ZB_FFI_OK);
        assert_eq!(
            zb_ffi_disconnect_host(handle_ptr, sid),
            ZB_FFI_ERR_SESSION_NOT_FOUND
        );

        zb_ffi_runtime_destroy(handle_ptr);
    }
}

#[cfg(feature = "c-abi")]
#[tokio::test]
async fn client_to_host_encrypted_0x02_microphone_uplink_roundtrip() {
    use zb_audio::{stereo_to_mono, AudioFrameDuration, AudioUplinkReceiver};
    use zb_ffi::{
        zb_ffi_disconnect_host, zb_ffi_push_mic_pcm, zb_ffi_runtime_destroy,
        zb_ffi_set_mic_enabled, ZbFfiRuntimeHandle, ZB_FFI_OK,
    };

    let client_kp = Arc::new(LocalDeviceKeypair::generate());
    let host_kp = LocalDeviceKeypair::generate();
    let (client_keys, host_keys) = perform_real_noise_ik_pair(&client_kp, &host_kp);

    let host_mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Cs4,
    )
    .expect("host mux");
    let host_addr = host_mux.local_addr();

    let runtime = Arc::new(ZbClientRuntime::with_config(ClientRuntimeConfig {
        local_keypair: client_kp,
        prefer_media_port_stepping: false,
        ..ClientRuntimeConfig::default()
    }));

    let cfg = base_stream_config("127.0.0.1", host_addr.port());
    let sid = runtime
        .connect_host_with_keys(cfg, None, client_keys)
        .await
        .expect("connect established");
    let info = runtime.get_session_info(sid).expect("session info");

    let (h2c, c2h) = host_keys.build_ciphers().expect("host ciphers");
    let mut host_crypto = MuxCryptoSession::new(
        host_keys.session_id,
        true,
        0,
        h2c,
        c2h,
        info.local_addr,
    );

    let handle_ptr = ZbFfiRuntimeHandle::from_arc(Arc::clone(&runtime));
    let mut mono_440hz = vec![0.0f32; 480];
    for (i, s) in mono_440hz.iter_mut().enumerate() {
        *s = (std::f32::consts::TAU * 440.0 * (i as f32) / 48_000.0).sin() * 0.7;
    }

    // SAFETY: Valid opaque runtime handle and stack PCM slice for synchronous C ABI calls.
    unsafe {
        assert_eq!(zb_ffi_set_mic_enabled(handle_ptr, sid, 1), ZB_FFI_OK);
        let enqueued = zb_ffi_push_mic_pcm(
            handle_ptr,
            sid,
            1,
            mono_440hz.as_ptr(),
            mono_440hz.len() as u32,
        );
        assert_eq!(enqueued, 1);
    }

    // Host receives the encrypted Channel 0x02 Client -> Host mic packet and decodes it!
    let mut rx_slot = PacketSlot::default();
    let mut uplink_rx =
        AudioUplinkReceiver::new(zb_proto::PathProfile::Lan { fec_ratio_pct: 5 }, AudioFrameDuration::Ms10)
            .expect("uplink rx");
    let mut decoded_stereo = [0.0f32; 960];
    let mut got_mic_pkt = false;

    let mut seen_events = Vec::new();
    for _ in 0..8 {
        match tokio::time::timeout(
            Duration::from_millis(500),
            host_mux.recv_dispatch_slot(&mut rx_slot, Some(&mut host_crypto)),
        )
        .await
        {
            Ok(Ok(MuxEvent::EncryptedData {
                channel: ChannelId::AudioStream,
                payload_len,
                ..
            })) => {
                let payload = slot_payload_slice(&rx_slot).expect("payload slice");
                let (n_samples, is_uplink) = uplink_rx
                    .decode_uplink_packet(&payload[..payload_len], true, &mut decoded_stereo)
                    .expect("decode uplink packet");
                assert!(is_uplink);
                assert_eq!(n_samples, 960);
                let mut mono_out = [0.0f32; 480];
                stereo_to_mono(&decoded_stereo, &mut mono_out).unwrap();
                let rms = (mono_out.iter().map(|&x| x * x).sum::<f32>() / 480.0).sqrt();
                assert!(rms > 0.2, "decoded uplink voice must carry non-silent 440Hz energy (rms={rms})");
                got_mic_pkt = true;
                break;
            }
            Ok(Ok(ev)) => {
                seen_events.push(format!("Ok({ev:?})"));
                continue;
            }
            other => {
                seen_events.push(format!("{other:?}"));
                break;
            }
        }
    }
    let sent_cnt = runtime.audio_uplink_packets_sent(sid).unwrap();
    assert!(
        got_mic_pkt,
        "host must receive encrypted 0x02 microphone uplink packet (sent={sent_cnt}, events={seen_events:?})"
    );
    assert!(sent_cnt >= 1);

    // SAFETY: Destroy handle cleanly once done.
    unsafe {
        let _ = zb_ffi_set_mic_enabled(handle_ptr, sid, 0);
        assert_eq!(zb_ffi_disconnect_host(handle_ptr, sid), ZB_FFI_OK);
        zb_ffi_runtime_destroy(handle_ptr);
    }
}
