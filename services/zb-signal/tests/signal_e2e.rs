#![allow(dead_code)]

#[path = "../src/punch.rs"]
mod punch;
#[path = "../src/registry.rs"]
mod registry;
#[path = "../src/relay.rs"]
mod relay;
#[path = "../src/server.rs"]
mod server;
#[path = "../src/stun.rs"]
mod stun;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::UdpSocket;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use zb_proto::{AEAD_TAG_BYTES, ChannelId, DeviceCode9, OuterFlags, ZbErrorCode};

use crate::registry::{
    AuthRateLimiter, CandidateKind, EndpointCandidate, NatType, PinFailureOutcome,
};
use crate::relay::{
    OUTER_HEADER_LEN, RELAY_BIND_ACK_LEN, RELAY_BIND_ACK_MAGIC, encode_relay_bind_frame,
};
use crate::server::{
    BINARY_HB_KIND_PING, BINARY_HB_KIND_PONG, ClientSignalMessage, ServerSignalMessage,
    SignalServerConfig, encode_binary_heartbeat, parse_binary_heartbeat, start_signal_server,
};
use crate::stun::{encode_binding_request, parse_binding_response};

fn build_opaque_encrypted_packet(session_id: u32, seq: u32, ciphertext: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(OUTER_HEADER_LEN + ciphertext.len() + AEAD_TAG_BYTES);
    pkt.push(ChannelId::VideoStream as u8);
    pkt.push(OuterFlags::ENCRYPTED.bits());
    pkt.extend_from_slice(&0u16.to_le_bytes());
    pkt.extend_from_slice(&session_id.to_le_bytes());
    pkt.extend_from_slice(&seq.to_le_bytes());
    pkt.extend_from_slice(ciphertext);
    // Opaque 16-byte AEAD authentication tag (relay never holds keys or decrypts).
    pkt.extend_from_slice(&[0x5Au8; AEAD_TAG_BYTES]);
    pkt
}

async fn send_json<S>(ws: &mut S, msg: &ClientSignalMessage)
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Debug,
{
    let text = serde_json::to_string(msg).expect("serialize client signal msg");
    ws.send(Message::Text(text)).await.expect("send ws text");
}

async fn recv_json<S>(ws: &mut S) -> ServerSignalMessage
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .expect("ws recv timeout")
        .expect("ws stream ended")
        .expect("ws frame error");
    match msg {
        Message::Text(text) => serde_json::from_str(&text).expect("parse server signal msg"),
        other => panic!("expected ws text frame, got {other:?}"),
    }
}

#[tokio::test]
async fn e2e_ws_registration_binary_heartbeat_and_synchronized_punch_dispatch() {
    let running = start_signal_server(SignalServerConfig::loopback_ephemeral())
        .await
        .expect("start signal server");
    let ws_url = format!("ws://{}/", running.ws_addr());

    let (mut host_ws, _) = connect_async(&ws_url).await.expect("connect host ws");
    let (mut client_ws, _) = connect_async(&ws_url).await.expect("connect client ws");

    // 1. Host registers with NAT3 and STUN reflexive candidate.
    send_json(
        &mut host_ws,
        &ClientSignalMessage::Register {
            device_id: [0xAA; 16],
            account_id: Some("team-zero".to_owned()),
            device_name: "Workstation-Host".to_owned(),
            ed25519_public: [0x11; 32],
            x25519_public: [0x22; 32],
            nat_type: NatType::PortRestrictedCone,
            port_delta: None,
            candidates: vec![EndpointCandidate {
                addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 10), 47990)),
                kind: CandidateKind::StunReflexive,
                priority: 100,
            }],
            measured_rtt_ms: 82,
            preferred_code: None,
        },
    )
    .await;

    let host_code = match recv_json(&mut host_ws).await {
        ServerSignalMessage::Registered {
            device_code,
            heartbeat_interval_secs,
            ..
        } => {
            assert!(DeviceCode9(device_code).is_valid());
            assert_eq!(heartbeat_interval_secs, 45);
            device_code
        }
        other => panic!("unexpected host reply: {other:?}"),
    };

    // 2. Host sends compact 16-byte binary standby heartbeat ping and receives 16-byte pong.
    let ping16 = encode_binary_heartbeat(BINARY_HB_KIND_PING, DeviceCode9(host_code), 123456);
    host_ws
        .send(Message::Binary(ping16.to_vec()))
        .await
        .expect("send binary ping");
    let pong_msg = tokio::time::timeout(Duration::from_secs(2), host_ws.next())
        .await
        .expect("pong timeout")
        .expect("stream")
        .expect("frame");
    match pong_msg {
        Message::Binary(bytes) => {
            let (kind, code, _ts) = parse_binary_heartbeat(&bytes).expect("valid 16B pong");
            assert_eq!(kind, BINARY_HB_KIND_PONG);
            assert_eq!(code.0, host_code);
        }
        other => panic!("expected 16B binary pong, got {other:?}"),
    }

    // 3. Client registers with NAT4 linear delta=2 and lower RTT (14ms).
    send_json(
        &mut client_ws,
        &ClientSignalMessage::Register {
            device_id: [0xBB; 16],
            account_id: Some("team-zero".to_owned()),
            device_name: "Phone-Client".to_owned(),
            ed25519_public: [0x33; 32],
            x25519_public: [0x44; 32],
            nat_type: NatType::Symmetric,
            port_delta: Some(2),
            candidates: vec![EndpointCandidate {
                addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 77), 41000)),
                kind: CandidateKind::StunReflexive,
                priority: 90,
            }],
            measured_rtt_ms: 14,
            preferred_code: None,
        },
    )
    .await;

    let _client_code = match recv_json(&mut client_ws).await {
        ServerSignalMessage::Registered { device_code, .. } => {
            assert!(DeviceCode9(device_code).is_valid());
            assert_ne!(device_code, host_code);
            device_code
        }
        other => panic!("unexpected client reply: {other:?}"),
    };

    // 4. Same-account device list returns both online devices.
    send_json(
        &mut client_ws,
        &ClientSignalMessage::ListAccountDevices {
            account_id: "team-zero".to_owned(),
        },
    )
    .await;
    match recv_json(&mut client_ws).await {
        ServerSignalMessage::AccountDevices { devices } => {
            assert_eq!(devices.len(), 2);
        }
        other => panic!("unexpected account devices reply: {other:?}"),
    }

    // 5. Client requests synchronized <10ms P2P punch with Host via 9-digit code.
    send_json(
        &mut client_ws,
        &ClientSignalMessage::RequestPunch {
            target_code: host_code,
            local_candidates: vec![EndpointCandidate {
                addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 77), 41000)),
                kind: CandidateKind::StunReflexive,
                priority: 90,
            }],
            local_nat_type: NatType::Symmetric,
            local_port_delta: Some(2),
            local_rtt_ms: 14,
        },
    )
    .await;

    let host_invite = match recv_json(&mut host_ws).await {
        ServerSignalMessage::PunchInvite { invite } => *invite,
        other => panic!("expected host PunchInvite, got {other:?}"),
    };
    let client_invite = match recv_json(&mut client_ws).await {
        ServerSignalMessage::PunchInvite { invite } => *invite,
        other => panic!("expected client PunchInvite, got {other:?}"),
    };

    assert_eq!(host_invite.punch_key, client_invite.punch_key);
    assert_ne!(host_invite.punch_key, [0u8; 32]);
    assert_eq!(host_invite.session_token, client_invite.session_token);
    assert_ne!(host_invite.session_token, 0);
    assert_eq!(
        host_invite.punch_start_unix_ms,
        client_invite.punch_start_unix_ms
    );
    assert_eq!(host_invite.sync_window_ms, 10);
    assert!(host_invite.is_host_role);
    assert!(!client_invite.is_host_role);
    // Verify RTT compensation aligns physical launch instants within < 10ms.
    let host_fire_offset = 41 + host_invite.start_delay_ms; // 82/2
    let client_fire_offset = 7 + client_invite.start_delay_ms; // 14/2
    assert!(
        host_fire_offset.abs_diff(client_fire_offset) < 10,
        "physical launch skew must be < 10ms"
    );
    // Host receives linear NAT4 predicted port window for Client.
    assert_eq!(host_invite.predicted_peer_ports.len(), 32);
    assert_eq!(host_invite.predicted_peer_ports[0], 41002);

    // 6. Verify 3-failure PIN lockout over WebSocket triggers 10s cooldown.
    for expected_rem in [2u8, 1u8] {
        send_json(
            &mut client_ws,
            &ClientSignalMessage::VerifyPinAttempt {
                device_fingerprint: "ws-pin-test-fp".to_owned(),
                pin_valid: false,
                client_ip: None,
            },
        )
        .await;
        match recv_json(&mut client_ws).await {
            ServerSignalMessage::PinCheckResult {
                allowed,
                remaining_attempts,
                cooldown_secs,
            } => {
                assert!(!allowed);
                assert_eq!(remaining_attempts, Some(expected_rem));
                assert_eq!(cooldown_secs, None);
            }
            other => panic!("unexpected pin reply: {other:?}"),
        }
    }
    send_json(
        &mut client_ws,
        &ClientSignalMessage::VerifyPinAttempt {
            device_fingerprint: "ws-pin-test-fp".to_owned(),
            pin_valid: false,
            client_ip: None,
        },
    )
    .await;
    match recv_json(&mut client_ws).await {
        ServerSignalMessage::PinCheckResult {
            allowed,
            cooldown_secs,
            ..
        } => {
            assert!(!allowed);
            assert_eq!(cooldown_secs, Some(10));
        }
        other => panic!("unexpected locked pin reply: {other:?}"),
    }

    // Attempting to bypass lockout by self-reporting pin_valid=true MUST be rejected.
    send_json(
        &mut client_ws,
        &ClientSignalMessage::VerifyPinAttempt {
            device_fingerprint: "ws-pin-test-fp".to_owned(),
            pin_valid: true,
            client_ip: None,
        },
    )
    .await;
    match recv_json(&mut client_ws).await {
        ServerSignalMessage::Error { code, .. } => {
            assert_eq!(code, ZbErrorCode::PermissionDenied as u32);
        }
        other => panic!("expected PermissionDenied on self-reset bypass, got {other:?}"),
    }

    running.shutdown().await;
}

#[tokio::test]
async fn e2e_dual_port_rfc5780_stun_and_zero_decrypt_micro_relay() {
    let running = start_signal_server(SignalServerConfig::loopback_ephemeral())
        .await
        .expect("start signal server");
    let (stun_a, stun_b) = running.stun_addrs();
    let ws_url = format!("ws://{}/", running.ws_addr());

    // --- Part A: Dual-port RFC 5780 STUN verification ---
    let stun_client = UdpSocket::bind("127.0.0.1:0").await.expect("bind stun client");
    let stun_client_addr = stun_client.local_addr().unwrap();

    // Standard Binding Request to port_a
    let tx_a = [0xA1; 12];
    let mut req = [0u8; 64];
    let len = encode_binding_request(&tx_a, false, false, &mut req).unwrap();
    stun_client.send_to(&req[..len], stun_a).await.unwrap();

    let mut rx = [0u8; 256];
    let (n, from) = tokio::time::timeout(Duration::from_secs(2), stun_client.recv_from(&mut rx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(from, stun_a);
    let parsed = parse_binding_response(&rx[..n]).unwrap();
    assert_eq!(parsed.xor_mapped_address, Some(stun_client_addr));
    assert_eq!(parsed.response_origin, Some(stun_a));
    assert_eq!(parsed.other_address, Some(stun_b));

    // CHANGE-REQUEST(Change-Port) to port_a -> reply MUST arrive from port_b
    let tx_cp = [0xB2; 12];
    let len = encode_binding_request(&tx_cp, false, true, &mut req).unwrap();
    stun_client.send_to(&req[..len], stun_a).await.unwrap();
    let (n, from) = tokio::time::timeout(Duration::from_secs(2), stun_client.recv_from(&mut rx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(from, stun_b, "CHANGE-REQUEST Change-Port must come from port_b");
    let parsed_cp = parse_binding_response(&rx[..n]).unwrap();
    assert_eq!(parsed_cp.transaction_id, tx_cp);
    assert_eq!(parsed_cp.xor_mapped_address, Some(stun_client_addr));
    assert_eq!(parsed_cp.response_origin, Some(stun_b));
    assert_eq!(parsed_cp.other_address, Some(stun_a));

    // --- Part B: Tier 5 Zero-Decrypt Micro-Relay allocated via WebSocket ---
    let (mut host_ws, _) = connect_async(&ws_url).await.expect("connect host");
    let (mut client_ws, _) = connect_async(&ws_url).await.expect("connect client");

    send_json(
        &mut host_ws,
        &ClientSignalMessage::Register {
            device_id: [0x10; 16],
            account_id: None,
            device_name: "Relay-Host".to_owned(),
            ed25519_public: [0x11; 32],
            x25519_public: [0x12; 32],
            nat_type: NatType::Symmetric,
            port_delta: None,
            candidates: vec![],
            measured_rtt_ms: 25,
            preferred_code: None,
        },
    )
    .await;
    let host_code = match recv_json(&mut host_ws).await {
        ServerSignalMessage::Registered { device_code, .. } => device_code,
        other => panic!("unexpected host reg: {other:?}"),
    };

    send_json(
        &mut client_ws,
        &ClientSignalMessage::Register {
            device_id: [0x20; 16],
            account_id: None,
            device_name: "Relay-Client".to_owned(),
            ed25519_public: [0x21; 32],
            x25519_public: [0x22; 32],
            nat_type: NatType::Symmetric,
            port_delta: None,
            candidates: vec![],
            measured_rtt_ms: 30,
            preferred_code: None,
        },
    )
    .await;
    let _ = recv_json(&mut client_ws).await;

    let session_id = 0x55AA_1234u32;
    send_json(
        &mut client_ws,
        &ClientSignalMessage::RequestRelay {
            target_code: host_code,
            session_id,
            local_udp_addr: None,
        },
    )
    .await;

    let (relay_addr_h, role_h, token_h) = match recv_json(&mut host_ws).await {
        ServerSignalMessage::RelayAllocated {
            session_id: sid,
            relay_addr,
            role,
            bind_token,
            ..
        } => {
            assert_eq!(sid, session_id);
            (relay_addr, role, bind_token)
        }
        other => panic!("expected host RelayAllocated: {other:?}"),
    };
    let (relay_addr_c, role_c, token_c) = match recv_json(&mut client_ws).await {
        ServerSignalMessage::RelayAllocated {
            session_id: sid,
            relay_addr,
            role,
            bind_token,
            ..
        } => {
            assert_eq!(sid, session_id);
            (relay_addr, role, bind_token)
        }
        other => panic!("expected client RelayAllocated: {other:?}"),
    };
    assert_eq!(relay_addr_h, relay_addr_c);
    assert_ne!(role_h, role_c);

    // Both peers bind their local UDP sockets via authenticated ZBRB tokens.
    let udp_host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    let bind_h = encode_relay_bind_frame(session_id, role_h, &token_h);
    udp_host.send_to(&bind_h, relay_addr_h).await.unwrap();
    let mut ack = [0u8; 32];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), udp_host.recv_from(&mut ack))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, RELAY_BIND_ACK_LEN);
    assert_eq!(&ack[0..4], RELAY_BIND_ACK_MAGIC);

    let bind_c = encode_relay_bind_frame(session_id, role_c, &token_c);
    udp_client.send_to(&bind_c, relay_addr_c).await.unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), udp_client.recv_from(&mut ack))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, RELAY_BIND_ACK_LEN);
    assert_eq!(&ack[0..4], RELAY_BIND_ACK_MAGIC);

    // Unauthorized attacker packet with matching session_id MUST be dropped.
    let forged = build_opaque_encrypted_packet(session_id, 99, b"forged-spoof-attempt");
    udp_attacker.send_to(&forged, relay_addr_h).await.unwrap();
    let mut rx_buf = [0u8; 512];
    let attacker_res = tokio::time::timeout(
        Duration::from_millis(120),
        udp_host.recv_from(&mut rx_buf),
    )
    .await;
    assert!(attacker_res.is_err(), "attacker datagram must be dropped");
    assert!(
        running
            .relay_table()
            .metrics()
            .dropped_unauthorized
            .load(Ordering::Relaxed)
            >= 1
    );

    // Client -> Host opaque encrypted datagram is blindly forwarded byte-for-byte.
    let encrypted_c2h = build_opaque_encrypted_packet(session_id, 1, b"opaque-chacha20-ciphertext");
    udp_client
        .send_to(&encrypted_c2h, relay_addr_c)
        .await
        .unwrap();
    let (n, from) = tokio::time::timeout(Duration::from_secs(2), udp_host.recv_from(&mut rx_buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(from, relay_addr_h);
    assert_eq!(&rx_buf[..n], encrypted_c2h.as_slice());

    // Host -> Client opaque encrypted datagram is blindly forwarded byte-for-byte.
    let encrypted_h2c = build_opaque_encrypted_packet(session_id, 2, b"opaque-aes256gcm-frame");
    udp_host
        .send_to(&encrypted_h2c, relay_addr_h)
        .await
        .unwrap();
    let (n, from) = tokio::time::timeout(Duration::from_secs(2), udp_client.recv_from(&mut rx_buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(from, relay_addr_c);
    assert_eq!(&rx_buf[..n], encrypted_h2c.as_slice());

    running.shutdown().await;
}

#[test]
fn exponential_lockout_ladder_10_60_300_across_ip_and_fingerprint() {
    let limiter = AuthRateLimiter::new(50.0, 50.0);
    let ip_a = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 50));
    let ip_b = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 51));
    let fp = "stable-hw-fingerprint";
    let mut t = 10_000u64;

    // 3 failures -> 10s lock
    limiter.record_pin_failure(ip_a, fp, t);
    limiter.record_pin_failure(ip_a, fp, t);
    assert_eq!(
        limiter.record_pin_failure(ip_a, fp, t),
        PinFailureOutcome::Locked { cooldown_secs: 10 }
    );
    // Rotating IP while keeping same fingerprint is STILL locked!
    assert!(limiter.check_allowed(ip_b, fp, t + 2_000).is_err());

    // After 10s, 3 more failures -> 60s lock
    t += 10_000;
    limiter.record_pin_failure(ip_a, fp, t);
    limiter.record_pin_failure(ip_a, fp, t);
    assert_eq!(
        limiter.record_pin_failure(ip_a, fp, t),
        PinFailureOutcome::Locked { cooldown_secs: 60 }
    );

    // After 60s, 3 more failures -> 300s lock
    t += 60_000;
    limiter.record_pin_failure(ip_a, fp, t);
    limiter.record_pin_failure(ip_a, fp, t);
    assert_eq!(
        limiter.record_pin_failure(ip_a, fp, t),
        PinFailureOutcome::Locked { cooldown_secs: 300 }
    );
}

#[tokio::test]
async fn e2e_security_guards_heartbeat_hijack_relay_auth_pin_bypass_lookup_limit_and_reconnect() {
    let running = start_signal_server(SignalServerConfig::loopback_ephemeral())
        .await
        .expect("start signal server");
    let ws_url = format!("ws://{}/", running.ws_addr());

    let (mut host_ws, _) = connect_async(&ws_url).await.expect("connect host");
    let (mut client_ws, _) = connect_async(&ws_url).await.expect("connect client");
    let (mut rogue_ws, _) = connect_async(&ws_url).await.expect("connect rogue");
    let (mut unauth_ws, _) = connect_async(&ws_url).await.expect("connect unauth");

    let original_host_cand = EndpointCandidate {
        addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 10), 47990)),
        kind: CandidateKind::StunReflexive,
        priority: 100,
    };

    // Register Host, Client, and a third Rogue peer.
    send_json(
        &mut host_ws,
        &ClientSignalMessage::Register {
            device_id: [0xA1; 16],
            account_id: Some("sec-acct".to_owned()),
            device_name: "Victim-Host".to_owned(),
            ed25519_public: [0x11; 32],
            x25519_public: [0x12; 32],
            nat_type: NatType::FullCone,
            port_delta: None,
            candidates: vec![original_host_cand.clone()],
            measured_rtt_ms: 20,
            preferred_code: None,
        },
    )
    .await;
    let host_code = match recv_json(&mut host_ws).await {
        ServerSignalMessage::Registered { device_code, .. } => device_code,
        other => panic!("unexpected host reg: {other:?}"),
    };

    send_json(
        &mut client_ws,
        &ClientSignalMessage::Register {
            device_id: [0xB2; 16],
            account_id: Some("sec-acct".to_owned()),
            device_name: "Legit-Client".to_owned(),
            ed25519_public: [0x21; 32],
            x25519_public: [0x22; 32],
            nat_type: NatType::PortRestrictedCone,
            port_delta: None,
            candidates: vec![EndpointCandidate {
                addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 47990)),
                kind: CandidateKind::StunReflexive,
                priority: 90,
            }],
            measured_rtt_ms: 20,
            preferred_code: None,
        },
    )
    .await;
    let _ = recv_json(&mut client_ws).await;

    send_json(
        &mut rogue_ws,
        &ClientSignalMessage::Register {
            device_id: [0xCC; 16],
            account_id: None,
            device_name: "Rogue-Peer".to_owned(),
            ed25519_public: [0x31; 32],
            x25519_public: [0x32; 32],
            nat_type: NatType::Symmetric,
            port_delta: None,
            candidates: vec![],
            measured_rtt_ms: 15,
            preferred_code: None,
        },
    )
    .await;
    let _ = recv_json(&mut rogue_ws).await;

    // 1. Unauthenticated socket attempting Heartbeat hijack -> UntrustedPeer.
    let hijack_cand = EndpointCandidate {
        addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 99), 6666)),
        kind: CandidateKind::StunReflexive,
        priority: 999,
    };
    send_json(
        &mut unauth_ws,
        &ClientSignalMessage::Heartbeat {
            device_code: host_code,
            nat_type: Some(NatType::Symmetric),
            port_delta: Some(Some(9)),
            candidates: Some(vec![hijack_cand.clone()]),
            measured_rtt_ms: Some(1),
        },
    )
    .await;
    match recv_json(&mut unauth_ws).await {
        ServerSignalMessage::Error { code, .. } => {
            assert_eq!(code, ZbErrorCode::UntrustedPeer as u32);
        }
        other => panic!("expected UntrustedPeer on unauth heartbeat, got {other:?}"),
    }

    // Registered Rogue socket attempting Heartbeat for Victim's device_code -> PermissionDenied.
    send_json(
        &mut rogue_ws,
        &ClientSignalMessage::Heartbeat {
            device_code: host_code,
            nat_type: Some(NatType::Symmetric),
            port_delta: None,
            candidates: Some(vec![hijack_cand]),
            measured_rtt_ms: None,
        },
    )
    .await;
    match recv_json(&mut rogue_ws).await {
        ServerSignalMessage::Error { code, .. } => {
            assert_eq!(code, ZbErrorCode::PermissionDenied as u32);
        }
        other => panic!("expected PermissionDenied on cross-device heartbeat, got {other:?}"),
    }

    // Verify Victim's candidates and NAT type were NOT mutated!
    send_json(
        &mut client_ws,
        &ClientSignalMessage::LookupByCode {
            target_code: host_code,
        },
    )
    .await;
    match recv_json(&mut client_ws).await {
        ServerSignalMessage::PeerInfo { record } => {
            assert_eq!(record.nat_type, NatType::FullCone);
            assert_eq!(record.candidates, vec![original_host_cand.clone()]);
        }
        other => panic!("expected untouched victim record, got {other:?}"),
    }

    // 2. Unauthenticated VerifyPinAttempt bypass -> UntrustedPeer.
    send_json(
        &mut unauth_ws,
        &ClientSignalMessage::VerifyPinAttempt {
            device_fingerprint: "some-fp".to_owned(),
            pin_valid: true,
            client_ip: Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1))),
        },
    )
    .await;
    match recv_json(&mut unauth_ws).await {
        ServerSignalMessage::Error { code, .. } => {
            assert_eq!(code, ZbErrorCode::UntrustedPeer as u32);
        }
        other => panic!("expected UntrustedPeer on unauth VerifyPinAttempt, got {other:?}"),
    }

    // Oversized device_fingerprint (> 128 B) -> PayloadTooLarge.
    send_json(
        &mut rogue_ws,
        &ClientSignalMessage::VerifyPinAttempt {
            device_fingerprint: "f".repeat(129),
            pin_valid: false,
            client_ip: None,
        },
    )
    .await;
    match recv_json(&mut rogue_ws).await {
        ServerSignalMessage::Error { code, .. } => {
            assert_eq!(code, ZbErrorCode::PayloadTooLarge as u32);
        }
        other => panic!("expected PayloadTooLarge on oversized fingerprint, got {other:?}"),
    }

    // 3. Allocate Relay between Client & Host, then verify Rogue cannot Refresh or Release it.
    let sid = 0x7777_8888u32;
    send_json(
        &mut client_ws,
        &ClientSignalMessage::RequestRelay {
            target_code: host_code,
            session_id: sid,
            local_udp_addr: None,
        },
    )
    .await;
    let _ = recv_json(&mut host_ws).await;
    let _ = recv_json(&mut client_ws).await;

    send_json(&mut rogue_ws, &ClientSignalMessage::RefreshRelay { session_id: sid }).await;
    match recv_json(&mut rogue_ws).await {
        ServerSignalMessage::Error { code, .. } => {
            assert_eq!(code, ZbErrorCode::PermissionDenied as u32);
        }
        other => panic!("expected PermissionDenied on rogue RefreshRelay, got {other:?}"),
    }

    send_json(&mut rogue_ws, &ClientSignalMessage::ReleaseRelay { session_id: sid }).await;
    match recv_json(&mut rogue_ws).await {
        ServerSignalMessage::Error { code, .. } => {
            assert_eq!(code, ZbErrorCode::PermissionDenied as u32);
        }
        other => panic!("expected PermissionDenied on rogue ReleaseRelay, got {other:?}"),
    }
    assert_eq!(running.relay_table().active_session_count(), 1);

    // Legitimate owner (Client) CAN refresh and then release the relay binding.
    send_json(&mut client_ws, &ClientSignalMessage::RefreshRelay { session_id: sid }).await;
    match recv_json(&mut client_ws).await {
        ServerSignalMessage::RelayRefreshed { session_id, .. } => assert_eq!(session_id, sid),
        other => panic!("expected RelayRefreshed for owner, got {other:?}"),
    }
    send_json(&mut client_ws, &ClientSignalMessage::ReleaseRelay { session_id: sid }).await;
    match recv_json(&mut client_ws).await {
        ServerSignalMessage::RelayReleased {
            session_id,
            released,
        } => {
            assert_eq!(session_id, sid);
            assert!(released);
        }
        other => panic!("expected RelayReleased for owner, got {other:?}"),
    }
    assert_eq!(running.relay_table().active_session_count(), 0);

    // 4. Reconnect race safety: Host reconnects on a new WS, then old WS closes;
    //    new WS MUST remain registered in peer_channels and receive PunchInvite.
    let (mut host_ws_new, _) = connect_async(&ws_url).await.expect("connect host new");
    send_json(
        &mut host_ws_new,
        &ClientSignalMessage::Register {
            device_id: [0xA1; 16],
            account_id: Some("sec-acct".to_owned()),
            device_name: "Victim-Host".to_owned(),
            ed25519_public: [0x11; 32],
            x25519_public: [0x12; 32],
            nat_type: NatType::FullCone,
            port_delta: None,
            candidates: vec![original_host_cand],
            measured_rtt_ms: 20,
            preferred_code: Some(host_code),
        },
    )
    .await;
    let _ = recv_json(&mut host_ws_new).await;

    // Close the old Host WS connection and give the server a moment to run disconnect cleanup.
    let _ = host_ws.close(None).await;
    drop(host_ws);
    tokio::time::sleep(Duration::from_millis(40)).await;

    send_json(
        &mut client_ws,
        &ClientSignalMessage::RequestPunch {
            target_code: host_code,
            local_candidates: vec![EndpointCandidate {
                addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 20), 47990)),
                kind: CandidateKind::StunReflexive,
                priority: 90,
            }],
            local_nat_type: NatType::PortRestrictedCone,
            local_port_delta: None,
            local_rtt_ms: 20,
        },
    )
    .await;
    match recv_json(&mut host_ws_new).await {
        ServerSignalMessage::PunchInvite { .. } => {}
        other => panic!("new host socket must still receive PunchInvite, got {other:?}"),
    }
    let _ = recv_json(&mut client_ws).await;

    // 5. LookupByCode burst is rate-limited via AuthRateLimiter (default burst capacity = 10).
    let mut rate_limited = false;
    for _ in 0..15 {
        send_json(
            &mut unauth_ws,
            &ClientSignalMessage::LookupByCode {
                target_code: host_code,
            },
        )
        .await;
        if let ServerSignalMessage::Error { code, .. } = recv_json(&mut unauth_ws).await {
            if code == ZbErrorCode::RateLimited as u32 {
                rate_limited = true;
                break;
            }
        }
    }
    assert!(rate_limited, "LookupByCode burst must trigger RateLimited");

    running.shutdown().await;
}
