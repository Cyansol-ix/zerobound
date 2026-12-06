//! M1-T11 integration test suite for `zb-daemon`:
//! 1. Real Unix Domain Socket (`0600` chmod + macOS `LOCAL_PEERPID`/`getpeereid`) & 16B LE binary
//!    `ZbIpcHeader` roundtrip across all `IpcMsgType` commands + invalid magic / `> 1 MiB` rejection.
//! 2. `StandbyDaemonController` lazy 6.0 MiB `ArenaSlabPool` allocation on session start & OS
//!    reclamation after standby return + `PrivacyScreenWatchdog` 5s timeout & 3x CAD restore.
//! 3. End-to-end M1 encrypted loopback pipeline:
//!    `zb-crypto` (`Ed25519` + `SPAKE2` + `Noise_IK` 1-RTT) ->
//!    `zb-net` (`SinglePortMux` + `ArenaSlabPool` + `0x01..0x05` mux + `ClockSyncTracker`) ->
//!    `zb-audio` (`LowDelayAudioCodec` + `AudioJitterSync`) ->
//!    `zb-input` (`InputRedundancyPacker`/`Receiver` + `InputWatchdog`) ->
//!    `zb-codec` (`EncodePipelineScheduler` + `LatestFrameQueue`).

use bytes::Bytes;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use zb_audio::{
    AudioFrameDuration, AudioJitterSync, AudioStreamConfig, LowDelayAudioCodec, OpusStreamCodec,
    WsolaSyncController, interleaved_samples,
};
use zb_capture::{CapturedFrame, MediaError, NativeFrameHandle};
use zb_codec::{
    EncodePipelineScheduler, EncodedSlicePacket, EncoderConfig, HardwareVideoEncoder,
    LatestFrameQueue, LtrRecoveryHint, default_low_latency_config,
};
use zb_crypto::{
    CipherSuite, InMemoryTrustStore, LocalDeviceKeypair, NoiseHandshakeSession, NoiseIkSession,
    Spake2Pairer, Spake2PairingSession, TrustStore, TrustedPeerRecord,
};
#[cfg_attr(not(unix), allow(unused_imports))]
use zb_daemon::{
    DaemonIpcServer, DaemonRole, DesktopKind, HostConfig, HostDesktopBridge, IPC_HEADER_BYTES,
    LocalIpcServer, PrivacyRestoreReason, PrivacyScreenWatchdog, PrivacyWatchdogConfig,
    SESSION_RECLAIM_DELAY_MS, SecureDesktopEvtMsg, SessionDecisionMsg, SessionRequestMsg,
    StandbyDaemonController, TelemetrySnapshot, UI_DETACH_EXIT_DEADLINE_MS, UiDetachMsg,
    build_ipc_frame, build_standby_runtime, decode_ping_payload, decode_status_snapshot,
    decode_telemetry_snapshot, encode_host_config, encode_ping_payload, encode_secure_desktop_evt,
    encode_session_decision, encode_session_request, encode_telemetry_snapshot, encode_ui_detach,
};
use zb_input::{
    DiscreteEventKind, HidKeyCode, InputError, InputEvent, InputInjector, InputRedundancyPacker,
    InputRedundancyReceiver, InputWatchdog, InputWatchdogPolicy, STUCK_KEY_TIMEOUT_MS,
    WatchdogAction,
};
use zb_net::{ClockSyncTracker, DscpClass, MuxCryptoSession, MuxEvent, SinglePortMux};
#[cfg_attr(not(unix), allow(unused_imports))]
use zb_proto::{
    ArenaSlabPool, AudioPacketHeader, ChannelId, ColorSpace, ControlFrameType, ControlStreamHeader,
    DeviceCode9, DeviceId, FrameTimestamp, HardwareBackend, IPC_MAX_PAYLOAD_BYTES, IPC_VERSION,
    IpcMsgType, NetPathType, PathProfile, PixelFormat, VideoCodecType, VideoPacketHeader,
    ZbIpcHeader, parse_audio_packet, parse_control_packet, parse_telemetry_packet,
    parse_video_header, slot_commit_payload, slot_payload_slice, slot_payload_writer,
    write_audio_header, write_control_header, write_telemetry_packet, write_video_header,
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
#[cfg_attr(not(unix), allow(unused_imports))]
use zb_daemon::{extract_unix_peer_credentials, unix_ipc_roundtrip};

// ============================================================================
// Test 1: Real Unix Domain Socket 0600 + LOCAL_PEERPID + 16B Binary IPC Roundtrip
// ============================================================================

#[cfg(unix)]
#[test]
fn unix_ipc_permissions_peerpid_binary_roundtrip_and_rejection() {
    let rt = build_standby_runtime().expect("current_thread standby runtime");
    rt.block_on(async {
        let tmp_dir = tempfile::tempdir().expect("tempdir");
        let sock_path = tmp_dir
            .path()
            .join(format!("zb-agent-{}.sock", std::process::id()));
        let sock_str = sock_path.to_str().expect("utf8 sock path").to_string();

        let bridge = Arc::new(HostDesktopBridge::new());
        let server = Arc::new(LocalIpcServer::new(
            DaemonRole::UserAgent,
            sock_str.clone(),
            DeviceId([0x7Au8; 16]),
            Some(DeviceCode9(912_345_678)),
            "482910",
            Arc::clone(&bridge),
        ));

        let listener = server.bind_unix().expect("bind unix socket with 0600");

        // 1. Verify strict 0600 file permissions on the bound socket.
        let mode = std::fs::metadata(&sock_path)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "Unix IPC socket must have strict 0600 permissions");

        // Spawn single-connection acceptor verifying LOCAL_PEERPID & UID.
        let server_task = Arc::clone(&server);
        let accept_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let creds = extract_unix_peer_credentials(&stream).expect("LOCAL_PEERPID + getpeereid");
            assert_eq!(creds.pid, std::process::id());
            server_task
                .verify_peer_pid(creds.pid)
                .expect("peer pid verified");
            let served_creds = server_task
                .serve_unix_connection(stream)
                .await
                .expect("serve valid frames cleanly");
            assert_eq!(served_creds.pid, std::process::id());
            listener
        });

        let mut client = UnixStream::connect(&sock_path)
            .await
            .expect("connect to UDS");

        // 2. Ping roundtrip
        let ping_req =
            build_ipc_frame(IpcMsgType::Ping, 10, 0, &encode_ping_payload(123_456_789)).unwrap();
        let (hdr, pl) = unix_ipc_roundtrip(&mut client, &ping_req).await.unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::Ping as u16);
        assert_eq!(hdr.seq_id, 10);
        assert_eq!(decode_ping_payload(&pl).unwrap(), 123_456_789);

        // 3. GetStatusReq -> StatusSnapshot
        let status_req = build_ipc_frame(IpcMsgType::GetStatusReq, 11, 0, &[]).unwrap();
        let (hdr, pl) = unix_ipc_roundtrip(&mut client, &status_req).await.unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::StatusSnapshot as u16);
        let snap = decode_status_snapshot(&pl).unwrap();
        assert_eq!(snap.device_id, DeviceId([0x7Au8; 16]));
        assert_eq!(snap.device_code, Some(DeviceCode9(912_345_678)));
        assert_eq!(snap.current_pin, "482910");
        assert_eq!(snap.active_sessions, 0);
        assert!(!snap.lan_only_offline);

        // 4. StartHostCtrl -> updates HostConfig & returns updated StatusSnapshot
        let cfg = HostConfig {
            listen_port: 47991,
            max_bitrate_kbps: 60_000,
            allow_unattended: true,
            lan_only_offline: true,
        };
        let start_req =
            build_ipc_frame(IpcMsgType::StartHostCtrl, 12, 0, &encode_host_config(&cfg)).unwrap();
        let (hdr, pl) = unix_ipc_roundtrip(&mut client, &start_req).await.unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::StatusSnapshot as u16);
        let snap2 = decode_status_snapshot(&pl).unwrap();
        assert!(snap2.lan_only_offline);
        assert_eq!(server.host_config().listen_port, 47991);
        assert_eq!(server.host_config().max_bitrate_kbps, 60_000);

        // 5. SessionRequest + SessionDecision
        let sreq_pl = encode_session_request(&SessionRequestMsg {
            session_id: 77,
            peer_device_id: DeviceId([0xBB; 16]),
            net_path_tier: NetPathType::WanStunConeP2p,
            unattended: false,
            alias: "MacBook-Pro".into(),
        })
        .unwrap();
        let sreq = build_ipc_frame(IpcMsgType::SessionRequest, 13, 0, &sreq_pl).unwrap();
        let (hdr, pl) = unix_ipc_roundtrip(&mut client, &sreq).await.unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::SessionRequest as u16);
        assert_eq!(u32::from_le_bytes(pl[0..4].try_into().unwrap()), 77);
        assert_eq!(pl[4], 0); // queued for approval

        let sdec_pl = encode_session_decision(&SessionDecisionMsg {
            session_id: 77,
            accepted: true,
            enable_privacy_screen: true,
        });
        let sdec = build_ipc_frame(IpcMsgType::SessionDecision, 14, 0, &sdec_pl).unwrap();
        let (hdr, pl) = unix_ipc_roundtrip(&mut client, &sdec).await.unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::SessionDecision as u16);
        assert_eq!(u32::from_le_bytes(pl[4..8].try_into().unwrap()), 1);

        // 6. UiDetach -> returns <= 1000ms exit deadline + active_sessions
        let detach_pl = encode_ui_detach(&UiDetachMsg {
            ui_pid: std::process::id(),
            exit_deadline_ms: 1500, // server clamps to <= 1000ms SLA
        });
        let detach_req = build_ipc_frame(IpcMsgType::UiDetach, 15, 0, &detach_pl).unwrap();
        let (hdr, pl) = unix_ipc_roundtrip(&mut client, &detach_req).await.unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::UiDetach as u16);
        let deadline_ms = u32::from_le_bytes(pl[0..4].try_into().unwrap());
        assert_eq!(deadline_ms, UI_DETACH_EXIT_DEADLINE_MS as u32);
        assert!(server.is_ui_detached());

        // 7. MetricsPush (32B TelemetrySnapshot)
        let metrics = TelemetrySnapshot {
            rtt_us: 900,
            encode_us: 1_550,
            decode_us: 1_200,
            bitrate_kbps: 38_000,
            fps_x10: 1440,
            loss_permille: 0,
            path_tier: NetPathType::LanDirect as u8,
            idle_0fps: 0,
            privacy_active: 1,
            reserved0: 0,
            timestamp_us: 999_111_222,
        };
        let m_pl = encode_telemetry_snapshot(&metrics);
        assert_eq!(m_pl.len(), 32);
        let m_req = build_ipc_frame(IpcMsgType::MetricsPush, 16, 0, &m_pl).unwrap();
        let (hdr, pl) = unix_ipc_roundtrip(&mut client, &m_req).await.unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::MetricsPush as u16);
        assert_eq!(decode_telemetry_snapshot(&pl).unwrap(), metrics);

        // 8. SecureDesktopEvt -> updates HostDesktopBridge
        let sd_pl = encode_secure_desktop_evt(&SecureDesktopEvtMsg {
            desktop_kind: DesktopKind::UacSecure,
            net_path_tier: NetPathType::LanDirect,
            flags: 0,
        });
        let sd_req = build_ipc_frame(IpcMsgType::SecureDesktopEvt, 17, 0, &sd_pl).unwrap();
        let (hdr, pl) = unix_ipc_roundtrip(&mut client, &sd_req).await.unwrap();
        assert_eq!(hdr.msg_type, IpcMsgType::SecureDesktopEvt as u16);
        assert_eq!(pl[0], DesktopKind::UacSecure as u8);
        assert!(bridge.is_secure_desktop());

        drop(client);
        let listener = accept_handle.await.expect("first client cleanly finished");

        // 9. Rejection of invalid magic over live Unix socket
        let server_bad_magic = Arc::clone(&server);
        let bad_magic_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept bad magic");
            let res = server_bad_magic.serve_unix_connection(stream).await;
            (res, listener)
        });

        let mut bad_client = UnixStream::connect(&sock_path).await.unwrap();
        let mut bad_hdr = [0u8; IPC_HEADER_BYTES];
        bad_hdr[0..2].copy_from_slice(&0xBEEFu16.to_le_bytes()); // invalid magic
        bad_hdr[2] = IPC_VERSION;
        bad_client.write_all(&bad_hdr).await.unwrap();
        bad_client.flush().await.unwrap();
        let mut eof_probe = [0u8; 1];
        assert_eq!(bad_client.read(&mut eof_probe).await.unwrap(), 0);
        let (bad_res, listener) = bad_magic_task.await.unwrap();
        assert!(matches!(
            bad_res,
            Err(zb_daemon::DaemonError::Ipc(zb_proto::ProtoError::InvalidMagic(0xBEEF)))
        ));

        // 10. Rejection of > 1 MiB payload over live Unix socket BEFORE allocation
        let server_oversized = Arc::clone(&server);
        let oversized_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept oversized");
            server_oversized.serve_unix_connection(stream).await
        });

        let mut big_client = UnixStream::connect(&sock_path).await.unwrap();
        let oversized_hdr = ZbIpcHeader::new(IpcMsgType::Ping, 99, IPC_MAX_PAYLOAD_BYTES + 1, 0);
        let mut raw_hdr = [0u8; IPC_HEADER_BYTES];
        raw_hdr[0..2].copy_from_slice(&oversized_hdr.magic.to_le_bytes());
        raw_hdr[2] = oversized_hdr.version;
        raw_hdr[3] = oversized_hdr.flags;
        raw_hdr[4..6].copy_from_slice(&oversized_hdr.msg_type.to_le_bytes());
        raw_hdr[6..8].copy_from_slice(&oversized_hdr.reserved.to_le_bytes());
        raw_hdr[8..12].copy_from_slice(&oversized_hdr.seq_id.to_le_bytes());
        raw_hdr[12..16].copy_from_slice(&oversized_hdr.payload_len.to_le_bytes());
        big_client.write_all(&raw_hdr).await.unwrap();
        big_client.flush().await.unwrap();
        assert_eq!(big_client.read(&mut eof_probe).await.unwrap(), 0);
        let oversized_res = oversized_task.await.unwrap();
        assert!(matches!(
            oversized_res,
            Err(zb_daemon::DaemonError::Ipc(zb_proto::ProtoError::PayloadTooLarge { .. }))
        ));

        server.cleanup_unix_socket();
    });
}

// ============================================================================
// Test 2: Lazy ArenaSlabPool Lifecycle, Standby Loop & PrivacyScreenWatchdog
// ============================================================================

#[test]
fn standby_controller_lazy_pool_reclaim_and_privacy_watchdog() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let sock_path = tmp_dir
        .path()
        .join(format!("zb-standby-{}.sock", std::process::id()));
    let sock_str = sock_path.to_str().unwrap().to_string();

    let bridge = Arc::new(HostDesktopBridge::new());
    let restore_reasons = Arc::new(std::sync::Mutex::new(Vec::<PrivacyRestoreReason>::new()));
    let reasons_cb = Arc::clone(&restore_reasons);
    let watchdog = Arc::new(PrivacyScreenWatchdog::with_restore_callback(
        PrivacyWatchdogConfig::default(),
        move |reason| {
            reasons_cb.lock().unwrap().push(reason);
        },
    ));

    let ipc = Arc::new(LocalIpcServer::new(
        DaemonRole::UserAgent,
        sock_str,
        DeviceId([0x22; 16]),
        Some(DeviceCode9(555_666_777)),
        "909090",
        Arc::clone(&bridge),
    ));

    let controller = StandbyDaemonController::with_options(
        DaemonRole::UserAgent,
        Arc::clone(&ipc),
        "wss://signal.zerobound.invalid/v1",
        Arc::clone(&bridge),
        Arc::clone(&watchdog),
        0,
        SESSION_RECLAIM_DELAY_MS,
    );

    // Initially in standby: 0 bytes allocated for ArenaSlabPool!
    assert!(!controller.has_allocated_session_pool());
    assert_eq!(controller.allocated_pool_bytes(), 0);

    // Session start lazily allocates 6.0 MiB ArenaSlabPool.
    let allocated = controller.on_session_start(1, 100_000);
    assert_eq!(allocated, ArenaSlabPool::TOTAL_BYTES);
    assert!(controller.has_allocated_session_pool());
    assert_eq!(ipc.status_snapshot().active_sessions, 1);

    // Activate privacy screen; verify 5000ms heartbeat timeout forces restore within <= 500ms.
    watchdog.activate(100_000);
    assert!(watchdog.is_privacy_active());
    watchdog.on_heartbeat(102_000);
    assert_eq!(watchdog.tick(106_999), None);
    assert_eq!(
        watchdog.tick(107_000),
        Some(PrivacyRestoreReason::HeartbeatTimeout)
    );
    assert!(!watchdog.is_privacy_active());
    assert!(watchdog.last_restore_latency_us() <= 500_000);

    // Re-activate privacy screen; verify 3x Ctrl+Alt+Del emergency escape forces restore.
    watchdog.activate(110_000);
    assert!(!watchdog.on_cad_pressed(110_100));
    assert!(!watchdog.on_cad_pressed(110_300));
    assert!(watchdog.on_cad_pressed(110_600));
    assert!(!watchdog.is_privacy_active());
    assert_eq!(
        watchdog.last_restore_reason(),
        Some(PrivacyRestoreReason::EmergencyCtrlAltDel)
    );
    assert!(watchdog.last_restore_latency_us() <= 500_000);

    // Re-activate privacy screen and end session -> automatic NormalSessionEnd restore.
    watchdog.activate(115_000);
    assert_eq!(controller.on_session_end(1, 116_000), 0);
    assert!(!watchdog.is_privacy_active());
    assert_eq!(
        watchdog.last_restore_reason(),
        Some(PrivacyRestoreReason::NormalSessionEnd)
    );

    // Pool remains warm for < 5000ms, then reclaims back to OS at >= 5000ms.
    assert!(!controller.reclaim_if_idle(120_999));
    assert!(controller.has_allocated_session_pool());
    assert!(controller.reclaim_if_idle(121_000));
    assert!(!controller.has_allocated_session_pool());
    assert_eq!(controller.allocated_pool_bytes(), 0);
    assert_eq!(controller.pool_lifecycle_counts(), (1, 1));

    assert_eq!(
        *restore_reasons.lock().unwrap(),
        vec![
            PrivacyRestoreReason::HeartbeatTimeout,
            PrivacyRestoreReason::EmergencyCtrlAltDel,
            PrivacyRestoreReason::NormalSessionEnd,
        ]
    );

    // Verify single-thread current_thread runtime one-shot loop executes standby heartbeat cleanly.
    let rt = build_standby_runtime().expect("current_thread runtime");
    rt.block_on(async {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        controller
            .run_event_loop(rx, true)
            .await
            .expect("once mode standby loop");
        assert_eq!(controller.heartbeat_ticks(), 1);
    });
}

// ============================================================================
// Test 3: End-to-End M1 Encrypted Loopback Pipeline
// ============================================================================

struct LoopbackSliceEncoder {
    slice_count: u16,
    encoded_frames: u64,
}

impl HardwareVideoEncoder for LoopbackSliceEncoder {
    fn backend(&self) -> HardwareBackend {
        HardwareBackend::MacOsVideoToolbox
    }

    fn init_pipeline(&mut self, config: &EncoderConfig) -> Result<(), MediaError> {
        self.slice_count = config.slice_count.max(1);
        Ok(())
    }

    fn encode_zero_copy(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        mark_ltr_slot: Option<u8>,
        _ltr_recovery: Option<LtrRecoveryHint>,
        on_slice: &mut dyn FnMut(EncodedSlicePacket),
    ) -> Result<(), MediaError> {
        self.encoded_frames += 1;
        for slice_idx in 0..self.slice_count {
            let mut payload = vec![0u8; 256];
            payload[0..4].copy_from_slice(&(frame.timestamp.frame_seq as u32).to_le_bytes());
            payload[4..6].copy_from_slice(&slice_idx.to_le_bytes());
            payload[6] = u8::from(force_idr);
            on_slice(EncodedSlicePacket {
                frame_id: frame.timestamp.frame_seq,
                slice_index: slice_idx,
                total_slices: self.slice_count,
                is_idr: force_idr,
                is_gdr_intra_refresh: !force_idr,
                ltr_marked_slot: mark_ltr_slot,
                encode_finish_us: frame.timestamp.capture_done_us + 1_200,
                payload: Bytes::from(payload),
            });
        }
        Ok(())
    }

    fn reconfigure_bitrate(
        &mut self,
        _target_kbps: u32,
        _max_kbps: u32,
        _max_frame_bytes: Option<u32>,
    ) -> Result<(), MediaError> {
        Ok(())
    }

    fn switch_path_profile(&mut self, _profile: PathProfile) -> Result<(), MediaError> {
        Ok(())
    }
}

struct RecordingInputInjector {
    injected_count: AtomicUsize,
    released_all: AtomicBool,
}

impl RecordingInputInjector {
    fn new() -> Self {
        Self {
            injected_count: AtomicUsize::new(0),
            released_all: AtomicBool::new(false),
        }
    }
}

impl InputInjector for RecordingInputInjector {
    fn inject(&self, _event: InputEvent) -> Result<(), InputError> {
        self.injected_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn ensure_virtual_gamepad(&mut self, _slot_index: u8) -> Result<(), InputError> {
        Ok(())
    }

    fn remove_virtual_gamepad(&mut self, _slot_index: u8) -> Result<(), InputError> {
        Ok(())
    }

    fn release_all_keys(&self) {
        self.released_all.store(true, Ordering::Release);
    }
}

#[test]
fn end_to_end_m1_encrypted_loopback_pipeline() {
    let rt = build_standby_runtime().expect("current_thread runtime");
    rt.block_on(async {
        // --------------------------------------------------------------------
        // Stage 1: zb-crypto (Ed25519 + X25519 binding + SPAKE2 + Noise_IK 1-RTT)
        // --------------------------------------------------------------------
        let host_kp = LocalDeviceKeypair::generate();
        let client_kp = LocalDeviceKeypair::generate();

        // Verify Ed25519 -> X25519 static identity binding
        let host_binding_sig = host_kp.sign_x25519_binding();
        LocalDeviceKeypair::verify_x25519_binding(&host_kp.identity(), &host_binding_sig)
            .expect("host Ed25519->X25519 binding valid");

        // 6-digit PIN SPAKE2 pairing
        let pin = "739204";
        let mut sp_client =
            Spake2Pairer::new_client(pin, &client_kp.device_id().0, &host_kp.device_id().0)
                .unwrap();
        let mut sp_host =
            Spake2Pairer::new_host(pin, &client_kp.device_id().0, &host_kp.device_id().0).unwrap();

        let c_start = sp_client.start_message().unwrap();
        let h_start = sp_host.start_message().unwrap();
        let c_confirm = sp_client.process_peer_message(&h_start).unwrap();
        let h_confirm = sp_host.process_peer_message(&c_start).unwrap();
        let _ = sp_client.process_peer_message(&h_confirm).unwrap();
        let _ = sp_host.process_peer_message(&c_confirm).unwrap();
        assert_eq!(
            sp_client.finalize_shared_key().unwrap(),
            sp_host.finalize_shared_key().unwrap()
        );

        // Register paired client into Host TrustStore
        let mut trust_store = InMemoryTrustStore::new();
        trust_store
            .upsert_peer(TrustedPeerRecord {
                device_id: client_kp.device_id(),
                ed25519_public: client_kp.ed25519_public_bytes(),
                x25519_public: client_kp.x25519_public_bytes(),
                alias: "M1-Test-Client".into(),
                paired_at_unix_secs: 1_700_000_000,
                unattended_allowed: true,
            })
            .unwrap();

        // 1-RTT Noise_IK handshake
        let suite = CipherSuite::ChaCha20Poly1305;
        let mut noise_client =
            NoiseIkSession::new_initiator(&client_kp, &host_kp.x25519_public_bytes(), suite)
                .unwrap();
        let mut noise_host = NoiseIkSession::new_responder(&host_kp, suite, &trust_store).unwrap();

        let mut msg1 = [0u8; 512];
        let mut msg2 = [0u8; 512];
        let mut out_pl = [0u8; 256];

        let msg1_len = noise_client.write_message(b"hello-host", &mut msg1).unwrap();
        let p1_len = noise_host
            .read_message(&msg1[..msg1_len], &mut out_pl)
            .unwrap();
        assert_eq!(&out_pl[..p1_len], b"hello-host");

        let msg2_len = noise_host.write_message(b"hello-client", &mut msg2).unwrap();
        let p2_len = noise_client
            .read_message(&msg2[..msg2_len], &mut out_pl)
            .unwrap();
        assert_eq!(&out_pl[..p2_len], b"hello-client");
        assert!(noise_client.is_handshake_finished());
        assert!(noise_host.is_handshake_finished());

        let client_keys = noise_client.into_transport_keys().unwrap();
        let host_keys = noise_host.into_transport_keys().unwrap();
        assert_eq!(client_keys.session_id, host_keys.session_id);

        let (host_tx, host_rx) = host_keys.build_ciphers().unwrap();
        let (client_rx, client_tx) = client_keys.build_ciphers().unwrap();

        // --------------------------------------------------------------------
        // Stage 2: zb-net (SinglePortMux + ArenaSlabPool + 0x01..0x05 Mux)
        // --------------------------------------------------------------------
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let host_mux = SinglePortMux::bind_explicit(loopback, DscpClass::Ef).unwrap();
        let client_mux = SinglePortMux::bind_explicit(loopback, DscpClass::Ef).unwrap();
        let host_addr = host_mux.local_addr();
        let client_addr = client_mux.local_addr();

        let mut host_sess = MuxCryptoSession::new(
            host_keys.session_id,
            true,
            1,
            host_tx,
            host_rx,
            client_addr,
        );
        let mut client_sess = MuxCryptoSession::new(
            client_keys.session_id,
            false,
            1,
            client_tx,
            client_rx,
            host_addr,
        );

        let mut host_pool = ArenaSlabPool::new();
        let mut client_pool = ArenaSlabPool::new();

        // --------------------------------------------------------------------
        // Stage 3: Channel 0x01 Video (zb-codec EncodePipelineScheduler -> LatestFrameQueue)
        // --------------------------------------------------------------------
        let enc_cfg = default_low_latency_config(
            1920,
            1080,
            60,
            VideoCodecType::Hevc,
            PathProfile::Lan { fec_ratio_pct: 5 },
        );
        let mut scheduler = EncodePipelineScheduler::new(
            LoopbackSliceEncoder {
                slice_count: 4,
                encoded_frames: 0,
            },
            enc_cfg,
        )
        .unwrap();

        let mut latest_queue: LatestFrameQueue<u64> = LatestFrameQueue::new();
        assert_eq!(latest_queue.capacity(), 1);

        for frame_seq in 1u64..=3 {
            let cap_frame = CapturedFrame {
                handle: NativeFrameHandle::CpuFallback {
                    data: std::ptr::null(),
                    stride: 1920 * 4,
                    byte_len: 0,
                },
                lease: None,
                width: 1920,
                height: 1080,
                format: PixelFormat::Nv12,
                color_space: ColorSpace::Bt709Limited,
                is_hdr: false,
                timestamp: FrameTimestamp {
                    capture_start_us: frame_seq * 16_667,
                    capture_done_us: frame_seq * 16_667 + 400,
                    encode_done_us: 0,
                    frame_seq,
                },
                dirty_rects: Default::default(),
                cursor_included: false,
            };

            let mut slices = Vec::new();
            let outcome = scheduler
                .encode_frame(&cap_frame, &mut |pkt| slices.push(pkt))
                .unwrap();
            assert_eq!(outcome.slices_emitted, 4);

            // Transmit all 4 slices over encrypted UDP Channel 0x01
            for slice in slices {
                let tx_idx = host_pool.acquire().unwrap();
                let tx_slot = host_pool.slot_mut(tx_idx).unwrap();
                let vhdr = VideoPacketHeader {
                    capture_ts_us: cap_frame.timestamp.capture_done_us,
                    frame_id: slice.frame_id as u32,
                    group_id: frame_seq as u16,
                    pkt_idx: slice.slice_index,
                    data_cnt: slice.total_slices,
                    fec_cnt: 0,
                    orig_len: slice.payload.len() as u16,
                    slice_idx: slice.slice_index as u8,
                    codec_flags: u8::from(slice.is_idr),
                };
                let mut w = slot_payload_writer(tx_slot);
                let mut hdr_buf = [0u8; 24];
                write_video_header(&vhdr, &mut hdr_buf).unwrap();
                w.write_bytes(&hdr_buf).unwrap();
                w.write_bytes(&slice.payload).unwrap();
                let payload_len = w.written_len();
                slot_commit_payload(tx_slot, payload_len).unwrap();

                host_mux
                    .send_encrypted_slot(
                        &mut host_sess,
                        tx_slot,
                        ChannelId::VideoStream,
                        payload_len,
                        slice.is_idr,
                        client_addr,
                    )
                    .await
                    .unwrap();
                host_pool.release(tx_idx).unwrap();

                let rx_idx = client_pool.acquire().unwrap();
                let rx_slot = client_pool.slot_mut(rx_idx).unwrap();
                let ev = client_mux
                    .recv_dispatch_slot(rx_slot, Some(&mut client_sess))
                    .await
                    .unwrap();
                match ev {
                    MuxEvent::EncryptedData { channel, .. } => {
                        assert_eq!(channel, ChannelId::VideoStream);
                        let (parsed_vhdr, parsed_slice) =
                            parse_video_header(slot_payload_slice(rx_slot).unwrap()).unwrap();
                        assert_eq!(parsed_vhdr.frame_id, frame_seq as u32);
                        assert_eq!(parsed_slice.len(), 256);
                    }
                    other => panic!("unexpected video event: {other:?}"),
                }
                client_pool.release(rx_idx).unwrap();
            }

            // Push decoded frame ID into depth-1 LatestFrameQueue
            latest_queue.push(frame_seq);
        }

        // Queue depth strictly <= 1: frames 1 & 2 dropped as stale, only latest frame 3 remains!
        assert_eq!(latest_queue.dropped_stale_frames(), 2);
        assert_eq!(latest_queue.pop(), Some(3));

        // --------------------------------------------------------------------
        // Stage 4: Channel 0x02 Audio (zb-audio LowDelayAudioCodec + AudioJitterSync)
        // --------------------------------------------------------------------
        let audio_cfg = AudioStreamConfig {
            frame_duration: AudioFrameDuration::Ms5,
            ..AudioStreamConfig::default()
        };
        let mut audio_enc = LowDelayAudioCodec::new(audio_cfg).unwrap();
        let mut audio_dec = LowDelayAudioCodec::new(audio_cfg).unwrap();
        let mut jitter_sync = AudioJitterSync::new(PathProfile::Lan { fec_ratio_pct: 5 });

        let samples_cnt = interleaved_samples(AudioFrameDuration::Ms5);
        let pcm_in: Vec<f32> = (0..samples_cnt)
            .map(|i| ((i as f32) * 0.05).sin() * 0.4)
            .collect();
        let mut encoded_audio = [0u8; 1024];
        let audio_len = audio_enc.encode_f32(&pcm_in, &mut encoded_audio).unwrap();

        let tx_idx = host_pool.acquire().unwrap();
        let tx_slot = host_pool.slot_mut(tx_idx).unwrap();
        let ahdr = AudioPacketHeader {
            capture_ts_us: 50_000,
            frame_seq: 1,
            payload_len: audio_len as u16,
            codec_flags: 0x01,
            red_cnt: 0,
        };
        let mut ahdr_buf = [0u8; 16];
        write_audio_header(&ahdr, &mut ahdr_buf).unwrap();
        let mut w = slot_payload_writer(tx_slot);
        w.write_bytes(&ahdr_buf).unwrap();
        w.write_bytes(&encoded_audio[..audio_len]).unwrap();
        let a_pl_len = w.written_len();
        slot_commit_payload(tx_slot, a_pl_len).unwrap();

        host_mux
            .send_encrypted_slot(
                &mut host_sess,
                tx_slot,
                ChannelId::AudioStream,
                a_pl_len,
                false,
                client_addr,
            )
            .await
            .unwrap();
        host_pool.release(tx_idx).unwrap();

        let rx_idx = client_pool.acquire().unwrap();
        let rx_slot = client_pool.slot_mut(rx_idx).unwrap();
        let ev = client_mux
            .recv_dispatch_slot(rx_slot, Some(&mut client_sess))
            .await
            .unwrap();
        assert!(matches!(
            ev,
            MuxEvent::EncryptedData {
                channel: ChannelId::AudioStream,
                ..
            }
        ));
        let (parsed_ahdr, opus_bytes, _) =
            parse_audio_packet(slot_payload_slice(rx_slot).unwrap()).unwrap();
        let mut pcm_out = vec![0.0f32; samples_cnt];
        let dec_samples = audio_dec
            .decode_f32(Some(opus_bytes), &mut pcm_out, false)
            .unwrap();
        assert_eq!(dec_samples, samples_cnt);
        jitter_sync
            .push_audio_frame(parsed_ahdr.capture_ts_us, &pcm_out)
            .unwrap();
        let mut synced_pcm = vec![0.0f32; samples_cnt];
        let popped = jitter_sync.pop_synced_pcm(50_000, &mut synced_pcm);
        assert_eq!(popped, samples_cnt);
        client_pool.release(rx_idx).unwrap();

        // --------------------------------------------------------------------
        // Stage 5: Channel 0x03 Input (Redundancy Packer -> Encrypted UDP -> Receiver + Watchdog)
        // --------------------------------------------------------------------
        let mut packer = InputRedundancyPacker::new(PathProfile::Lan { fec_ratio_pct: 5 });
        let mut receiver = InputRedundancyReceiver::new();
        let mut watchdog = InputWatchdog::new(InputWatchdogPolicy::default(), 1_000);
        let injector = RecordingInputInjector::new();

        // Packet 1 (simulated LOST in transit): KeyDown 'W' (HID 0x1A)
        packer.push_event(DiscreteEventKind::KeyDown, 0x1A, 0).unwrap();
        let mut dropped_pkt = [0u8; 128];
        let _dropped_len = packer.pack_batch(&mut dropped_pkt).unwrap();

        // Packet 2 (arrives carrying N=3 redundant history including KeyDown 'W' + KeyDown Shift)
        packer.push_event(DiscreteEventKind::KeyDown, 0xE1, 0).unwrap();
        let mut arrived_pkt = [0u8; 128];
        let arrived_len = packer.pack_batch(&mut arrived_pkt).unwrap();

        let tx_idx = client_pool.acquire().unwrap();
        let tx_slot = client_pool.slot_mut(tx_idx).unwrap();
        let mut w = slot_payload_writer(tx_slot);
        w.write_bytes(&arrived_pkt[..arrived_len]).unwrap();
        let in_pl_len = w.written_len();
        slot_commit_payload(tx_slot, in_pl_len).unwrap();

        client_mux
            .send_encrypted_slot(
                &mut client_sess,
                tx_slot,
                ChannelId::RealtimeInput,
                in_pl_len,
                true,
                host_addr,
            )
            .await
            .unwrap();
        client_pool.release(tx_idx).unwrap();

        let rx_idx = host_pool.acquire().unwrap();
        let rx_slot = host_pool.slot_mut(rx_idx).unwrap();
        let ev = host_mux
            .recv_dispatch_slot(rx_slot, Some(&mut host_sess))
            .await
            .unwrap();
        assert!(matches!(
            ev,
            MuxEvent::EncryptedData {
                channel: ChannelId::RealtimeInput,
                ..
            }
        ));
        let batch = receiver
            .process_batch(slot_payload_slice(rx_slot).unwrap())
            .unwrap();
        // Both 'W' (recovered from redundancy!) and 'Shift' must be applied with 0 missed keys.
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.recovered_count(), 1);
        for dev in batch.events() {
            watchdog.on_discrete_event(dev, 1_010);
        }
        assert!(watchdog.pressed_keys().is_pressed(0x1A));
        assert!(watchdog.pressed_keys().is_pressed(0xE1));
        host_pool.release(rx_idx).unwrap();

        // Verify 300ms anti-stuck-key watchdog releases all held keys automatically.
        let action = watchdog.tick(1_010 + STUCK_KEY_TIMEOUT_MS, &injector);
        assert!(matches!(action, WatchdogAction::ActiveTimeoutReleased(_)));
        assert!(injector.released_all.load(Ordering::Acquire));
        assert!(!watchdog.pressed_keys().is_pressed(0x1A));
        assert!(!watchdog.pressed_keys().is_pressed(0xE1));
        // Confirm HidKeyCode usage cleanly
        assert_eq!(HidKeyCode(0x1A).0, 0x1A);

        // --------------------------------------------------------------------
        // Stage 6: Channel 0x04 ReliableControl
        // --------------------------------------------------------------------
        let ctrl_hdr = ControlStreamHeader {
            conv_seq: 1,
            unacked_sn: 0,
            stream_id: 0,
            wnd: 64,
            payload_len: 4,
            arq_cmd: 0x01,
            frame_type: ControlFrameType::SessionNegotiate as u8,
        };
        let tx_idx = client_pool.acquire().unwrap();
        let tx_slot = client_pool.slot_mut(tx_idx).unwrap();
        let mut chdr_buf = [0u8; 16];
        write_control_header(&ctrl_hdr, &mut chdr_buf).unwrap();
        let mut w = slot_payload_writer(tx_slot);
        w.write_bytes(&chdr_buf).unwrap();
        w.write_bytes(b"OK01").unwrap();
        let ctrl_len = w.written_len();
        slot_commit_payload(tx_slot, ctrl_len).unwrap();

        client_mux
            .send_encrypted_slot(
                &mut client_sess,
                tx_slot,
                ChannelId::ReliableControl,
                ctrl_len,
                false,
                host_addr,
            )
            .await
            .unwrap();
        client_pool.release(tx_idx).unwrap();

        let rx_idx = host_pool.acquire().unwrap();
        let rx_slot = host_pool.slot_mut(rx_idx).unwrap();
        let ev = host_mux
            .recv_dispatch_slot(rx_slot, Some(&mut host_sess))
            .await
            .unwrap();
        assert!(matches!(
            ev,
            MuxEvent::EncryptedData {
                channel: ChannelId::ReliableControl,
                ..
            }
        ));
        let (parsed_ctrl, ctrl_body, _) =
            parse_control_packet(slot_payload_slice(rx_slot).unwrap()).unwrap();
        assert_eq!(
            parsed_ctrl.frame_type,
            ControlFrameType::SessionNegotiate as u8
        );
        assert_eq!(ctrl_body, b"OK01");
        host_pool.release(rx_idx).unwrap();

        // --------------------------------------------------------------------
        // Stage 7: Channel 0x05 ProbeHeartbeat (ClockSyncTracker PTP-lite roundtrip)
        // --------------------------------------------------------------------
        let mut clock_sync = ClockSyncTracker::new();
        let sync_req = ClockSyncTracker::build_sync_request(1, 100_000);

        // Client -> Host 0x05 sync req
        let tx_idx = client_pool.acquire().unwrap();
        let tx_slot = client_pool.slot_mut(tx_idx).unwrap();
        let mut t_buf = [0u8; 56];
        write_telemetry_packet(&sync_req, &mut t_buf).unwrap();
        let mut w = slot_payload_writer(tx_slot);
        w.write_bytes(&t_buf).unwrap();
        let t_len = w.written_len();
        slot_commit_payload(tx_slot, t_len).unwrap();

        client_mux
            .send_encrypted_slot(
                &mut client_sess,
                tx_slot,
                ChannelId::ProbeHeartbeat,
                t_len,
                false,
                host_addr,
            )
            .await
            .unwrap();
        client_pool.release(tx_idx).unwrap();

        let rx_idx = host_pool.acquire().unwrap();
        let rx_slot = host_pool.slot_mut(rx_idx).unwrap();
        let _ = host_mux
            .recv_dispatch_slot(rx_slot, Some(&mut host_sess))
            .await
            .unwrap();
        let (recv_req, _) = parse_telemetry_packet(slot_payload_slice(rx_slot).unwrap()).unwrap();
        host_pool.release(rx_idx).unwrap();

        // Host -> Client 0x05 sync resp
        let sync_resp = ClockSyncTracker::build_sync_response(&recv_req, 100_450, 100_500);
        let tx_idx = host_pool.acquire().unwrap();
        let tx_slot = host_pool.slot_mut(tx_idx).unwrap();
        write_telemetry_packet(&sync_resp, &mut t_buf).unwrap();
        let mut w = slot_payload_writer(tx_slot);
        w.write_bytes(&t_buf).unwrap();
        let t_len = w.written_len();
        slot_commit_payload(tx_slot, t_len).unwrap();

        host_mux
            .send_encrypted_slot(
                &mut host_sess,
                tx_slot,
                ChannelId::ProbeHeartbeat,
                t_len,
                false,
                client_addr,
            )
            .await
            .unwrap();
        host_pool.release(tx_idx).unwrap();

        let rx_idx = client_pool.acquire().unwrap();
        let rx_slot = client_pool.slot_mut(rx_idx).unwrap();
        let _ = client_mux
            .recv_dispatch_slot(rx_slot, Some(&mut client_sess))
            .await
            .unwrap();
        let (recv_resp, _) = parse_telemetry_packet(slot_payload_slice(rx_slot).unwrap()).unwrap();
        client_pool.release(rx_idx).unwrap();

        let update = clock_sync.process_sync_packet(&recv_resp, 101_000);
        assert_eq!(update.rtt_us, 950);
        assert_eq!(clock_sync.sample_count(), 1);

        // Verify zero slot leaks across all 5 channels!
        assert_eq!(host_pool.available(), zb_proto::ARENA_SLAB_SLOT_COUNT);
        assert_eq!(client_pool.available(), zb_proto::ARENA_SLAB_SLOT_COUNT);
    });
}
