use std::fs;

use tempfile::TempDir;
use zb_crypto::{
    AntiReplayTracker, CipherSuite, CryptoError, FileTrustStore, InMemoryTrustStore,
    LocalDeviceKeypair, NoiseHandshakeSession, NoiseIkSession, PIN_MAX_ATTEMPTS,
    PIN_MAX_COOLDOWN_SECS, PIN_TTL_SECS, PinAttemptLimiter, REKEY_INTERVAL_SECS, REKEY_MAX_BYTES,
    REKEY_MAX_PACKETS, REKEY_TRANSITION_WINDOW_SECS, RekeyManager, SessionAead, Spake2Pairer,
    Spake2PairingSession, TrustStore, TrustedPeerRecord, ZbAeadCipher, derive_rekey_next,
    expand_seq_64, find_trusted_peer_by_x25519, preferred_cipher_suite, prepare_slot_for_encrypt,
    sign_punch_probe, slot_wire_bytes, verify_punch_probe,
};
use zb_proto::{
    AEAD_TAG_BYTES, ChannelId, DeviceId, OuterFlags, OuterHeader, PACKET_MAX_PAYLOAD_BYTES,
    PacketSlot, PunchProbePacket, build_implicit_nonce,
};

fn make_trusted_record(kp: &LocalDeviceKeypair, alias: &str, paired_at: u64) -> TrustedPeerRecord {
    let id = kp.identity();
    TrustedPeerRecord {
        device_id: id.device_id,
        ed25519_public: id.ed25519_public,
        x25519_public: id.x25519_public,
        alias: alias.to_owned(),
        paired_at_unix_secs: paired_at,
        unattended_allowed: true,
    }
}

fn encode_outer_header(hdr: &OuterHeader) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0] = hdr.channel_type;
    out[1] = hdr.flags;
    out[2..4].copy_from_slice(&hdr.hdr_ext.to_le_bytes());
    out[4..8].copy_from_slice(&hdr.session_id.to_le_bytes());
    out[8..12].copy_from_slice(&hdr.packet_seq.to_le_bytes());
    out
}

#[test]
fn ed25519_identity_sign_verify_and_x25519_binding() {
    let kp = LocalDeviceKeypair::generate();
    let expected_hash = blake3::hash(&kp.ed25519_public_bytes());
    assert_eq!(kp.device_id().0, expected_hash.as_bytes()[..16]);

    let message = b"ZeroBound session attestation payload";
    let sig = kp.sign(message);
    assert!(kp.verify_self(message, &sig).is_ok());
    assert!(LocalDeviceKeypair::verify(&kp.ed25519_public_bytes(), message, &sig).is_ok());

    // Tampered message fails strict verification.
    let mut tampered_msg = message.to_vec();
    tampered_msg[0] ^= 0x01;
    assert!(matches!(
        kp.verify_self(&tampered_msg, &sig),
        Err(CryptoError::AuthFailed)
    ));

    // Tampered signature fails strict verification.
    let mut tampered_sig = sig;
    tampered_sig[63] ^= 0x80;
    assert!(matches!(
        kp.verify_self(message, &tampered_sig),
        Err(CryptoError::AuthFailed)
    ));

    // X25519 static binding signature verifies and rejects tampered X25519 key.
    let binding_sig = kp.sign_x25519_binding();
    let mut ident = kp.identity();
    assert!(LocalDeviceKeypair::verify_x25519_binding(&ident, &binding_sig).is_ok());
    ident.x25519_public[0] ^= 0x01;
    assert!(matches!(
        LocalDeviceKeypair::verify_x25519_binding(&ident, &binding_sig),
        Err(CryptoError::AuthFailed)
    ));

    // Deterministic seed restoration reproduces identical DeviceId, Ed25519, and X25519 keys.
    let seed = [0x42u8; 32];
    let restored_a = LocalDeviceKeypair::from_ed25519_seed(seed);
    let restored_b = LocalDeviceKeypair::from_ed25519_seed(seed);
    assert_eq!(restored_a.identity(), restored_b.identity());
    assert_eq!(
        restored_a.diffie_hellman(&kp.x25519_public_bytes()).as_ref(),
        kp.diffie_hellman(&restored_a.x25519_public_bytes())
            .as_ref()
    );
}

#[test]
fn file_trust_store_roundtrip_and_integrity_protection() {
    let dir = TempDir::new().expect("create temp dir");
    let store_path = dir.path().join("trusted_peers.zbts");

    let peer_a = LocalDeviceKeypair::generate();
    let peer_b = LocalDeviceKeypair::generate();
    let rec_a = make_trusted_record(&peer_a, "Studio-MacBookPro", 1_730_000_001);
    let rec_b = make_trusted_record(&peer_b, "Gaming-Win11-4090", 1_730_000_050);

    {
        let mut store = FileTrustStore::open(&store_path).expect("open new file store");
        assert!(store.list_peers().expect("list").is_empty());
        store.upsert_peer(rec_a.clone()).expect("upsert peer A");
        store.upsert_peer(rec_b.clone()).expect("upsert peer B");
        assert_eq!(store.get_peer(&rec_a.device_id).unwrap(), Some(rec_a.clone()));
        assert_eq!(
            find_trusted_peer_by_x25519(&store, &rec_b.x25519_public).unwrap(),
            Some(rec_b.clone())
        );
    }

    // Re-open from disk and verify exact roundtrip.
    {
        let mut reopened = FileTrustStore::open(&store_path).expect("reopen file store");
        let list = reopened.list_peers().expect("list reopened");
        assert_eq!(list.len(), 2);
        assert_eq!(reopened.get_peer(&rec_a.device_id).unwrap(), Some(rec_a.clone()));
        assert_eq!(reopened.get_peer(&rec_b.device_id).unwrap(), Some(rec_b.clone()));

        assert!(reopened.remove_peer(&rec_a.device_id).expect("remove A"));
        assert!(!reopened.remove_peer(&rec_a.device_id).expect("remove A again"));
        assert_eq!(reopened.get_peer(&rec_a.device_id).unwrap(), None);
    }

    // Re-open after deletion and confirm persistence.
    {
        let reopened = FileTrustStore::open(&store_path).expect("reopen after remove");
        assert_eq!(reopened.list_peers().unwrap(), vec![rec_b]);
        assert_eq!(reopened.get_peer(&DeviceId([0u8; 16])).unwrap(), None);
    }

    // Flip 1 byte in file on disk -> BLAKE3 integrity check MUST reject corruption.
    let mut raw = fs::read(&store_path).expect("read raw trust store");
    raw[12] ^= 0xFF;
    fs::write(&store_path, &raw).expect("write corrupted store");
    assert!(matches!(
        FileTrustStore::open(&store_path),
        Err(CryptoError::KeyStore(_))
    ));
}

#[test]
fn spake2_valid_pin_succeeds_in_both_parallel_and_sequential_flows() {
    let client_id = b"client-dev-01";
    let host_id = b"host-dev-99";
    let pin = "482910";

    // Flow A: Symmetric parallel exchange (start_message on both sides).
    let mut client = Spake2Pairer::new_client(pin, client_id, host_id).unwrap();
    let mut host = Spake2Pairer::new_host(pin, client_id, host_id).unwrap();

    let c_pake = client.start_message().unwrap();
    let h_pake = host.start_message().unwrap();

    // Finalize MUST fail before mutual confirmation completes.
    assert!(client.finalize_shared_key().is_err());

    let c_confirm = client.process_peer_message(&h_pake).unwrap();
    let h_confirm = host.process_peer_message(&c_pake).unwrap();

    assert!(client.process_peer_message(&h_confirm).unwrap().is_empty());
    assert!(host.process_peer_message(&c_confirm).unwrap().is_empty());

    let key_c = client.finalize_shared_key().unwrap();
    let key_h = host.finalize_shared_key().unwrap();
    assert_eq!(key_c, key_h);
    assert_ne!(key_c, [0u8; 32]);

    // Flow B: Sequential 1.5-RTT Client -> Host -> Client -> Host exchange.
    let mut client2 = Spake2Pairer::new_client(pin, client_id, host_id).unwrap();
    let mut host2 = Spake2Pairer::new_host(pin, client_id, host_id).unwrap();

    let msg1 = client2.start_message().unwrap();
    let msg2 = host2.process_peer_message(&msg1).unwrap();
    let msg3 = client2.process_peer_message(&msg2).unwrap();
    assert!(host2.process_peer_message(&msg3).unwrap().is_empty());

    let key_c2 = client2.finalize_shared_key().unwrap();
    let key_h2 = host2.finalize_shared_key().unwrap();
    assert_eq!(key_c2, key_h2);
    // Fresh ephemeral randomness yields distinct shared keys across sessions.
    assert_ne!(key_c2, key_c);
}

#[test]
fn spake2_wrong_pin_fails_and_limiter_enforces_3_attempts_and_exponential_backoff() {
    let client_id = b"client-bad";
    let host_id = b"host-box";

    let mut client = Spake2Pairer::new_client("123456", client_id, host_id).unwrap();
    let mut host = Spake2Pairer::new_host("654321", client_id, host_id).unwrap();

    let c_pake = client.start_message().unwrap();
    let h_pake = host.start_message().unwrap();
    let c_confirm = client.process_peer_message(&h_pake).unwrap();
    let h_confirm = host.process_peer_message(&c_pake).unwrap();

    assert!(matches!(
        host.process_peer_message(&c_confirm),
        Err(CryptoError::AuthFailed)
    ));
    assert!(matches!(
        client.process_peer_message(&h_confirm),
        Err(CryptoError::AuthFailed)
    ));
    assert!(matches!(
        host.finalize_shared_key(),
        Err(CryptoError::AuthFailed)
    ));

    // Invalid PIN lengths/characters rejected.
    assert!(Spake2Pairer::new_client("12345", client_id, host_id).is_err());
    assert!(Spake2Pairer::new_client("12ab56", client_id, host_id).is_err());

    // PinAttemptLimiter: 3 failures invalidate PIN and trigger 2^k backoff capped at 900s.
    let mut now = 10_000u64;
    let mut limiter = PinAttemptLimiter::with_pin("654321", now).unwrap();
    let attacker = "198.51.100.7";
    let bystander = "203.0.113.42";

    assert_eq!(limiter.remaining_pin_attempts(), PIN_MAX_ATTEMPTS);
    assert!(limiter.check_allowed(attacker, now).is_ok());

    let out1 = limiter.record_failure(attacker, now);
    assert_eq!(out1.remaining_attempts, 2);
    assert!(!out1.pin_invalidated);
    assert_eq!(out1.cooldown_secs, 0);

    let out2 = limiter.record_failure(attacker, now);
    assert_eq!(out2.remaining_attempts, 1);
    assert!(!out2.pin_invalidated);
    assert_eq!(out2.cooldown_secs, 0);

    // 3rd wrong attempt immediately invalidates PIN and triggers 2^1 = 2s cooldown.
    let out3 = limiter.record_failure(attacker, now);
    assert_eq!(out3.remaining_attempts, 0);
    assert!(out3.pin_invalidated);
    assert_eq!(out3.cooldown_secs, 2);
    assert!(!limiter.is_pin_valid(now));
    assert_eq!(limiter.active_pin(now), None);

    // Bystander sees PIN invalidated, while attacker is explicitly RateLimited.
    assert!(matches!(
        limiter.check_allowed(attacker, now),
        Err(CryptoError::RateLimited { cooldown_secs: 2 })
    ));
    assert!(matches!(
        limiter.check_allowed(bystander, now),
        Err(CryptoError::HandshakeFailed(_))
    ));

    // Rotate PIN; attacker is STILL rate-limited until cooldown expires, while bystander is allowed.
    let _new_pin = limiter.rotate_pin(now);
    assert!(limiter.check_allowed(bystander, now).is_ok());
    assert!(matches!(
        limiter.check_allowed(attacker, now + 1),
        Err(CryptoError::RateLimited { cooldown_secs: 1 })
    ));

    // Verify exponential progression: 4s, 8s, 16s, ..., capped at 900s.
    let expected_cooldowns = [4u64, 8, 16, 32, 64, 128, 256, 512, 900, 900];
    now += 2; // Past initial 2s cooldown.
    for expected in expected_cooldowns {
        if !limiter.is_pin_valid(now) {
            limiter.rotate_pin(now);
        }
        assert!(limiter.check_allowed(attacker, now).is_ok());
        let outcome = limiter.record_failure(attacker, now);
        assert_eq!(outcome.cooldown_secs, expected);
        assert!(expected <= PIN_MAX_COOLDOWN_SECS);
        now += expected;
    }

    // Verify PIN TTL expiration (120s).
    let fresh_t = 50_000u64;
    let ttl_limiter = PinAttemptLimiter::with_pin("111222", fresh_t).unwrap();
    assert!(ttl_limiter.is_pin_valid(fresh_t + PIN_TTL_SECS - 1));
    assert!(!ttl_limiter.is_pin_valid(fresh_t + PIN_TTL_SECS));
}

#[test]
fn noise_ik_handshake_trusted_succeeds_and_untrusted_silently_rejected() {
    let host_kp = LocalDeviceKeypair::generate();
    let trusted_client_kp = LocalDeviceKeypair::generate();
    let rogue_client_kp = LocalDeviceKeypair::generate();

    let mut trust_store = InMemoryTrustStore::new();
    let trusted_record = make_trusted_record(&trusted_client_kp, "Trusted-Client", 1_730_000_100);
    trust_store.upsert_peer(trusted_record.clone()).unwrap();

    for suite in [
        CipherSuite::Aes256Gcm,
        CipherSuite::ChaCha20Poly1305,
        CipherSuite::Aes128Gcm,
    ] {
        let mut client = NoiseIkSession::new_initiator(
            &trusted_client_kp,
            &host_kp.x25519_public_bytes(),
            suite,
        )
        .unwrap();
        let mut host = NoiseIkSession::new_responder(&host_kp, suite, &trust_store).unwrap();

        let mut msg1_buf = [0u8; 512];
        let mut msg2_buf = [0u8; 512];
        let mut recv_payload1 = [0u8; 256];
        let mut recv_payload2 = [0u8; 256];

        let client_hello = b"caps=hevc,144hz,hdr";
        let host_reply = b"selected=hevc,144hz";

        let msg1_len = client.write_message(client_hello, &mut msg1_buf).unwrap();
        assert!(!client.is_handshake_finished());
        assert_eq!(client.session_id(), None);

        let p1_len = host
            .read_message(&msg1_buf[..msg1_len], &mut recv_payload1)
            .unwrap();
        assert_eq!(&recv_payload1[..p1_len], client_hello);
        assert_eq!(host.authenticated_peer(), Some(&trusted_record));

        let msg2_len = host.write_message(host_reply, &mut msg2_buf).unwrap();
        assert!(host.is_handshake_finished());

        let p2_len = client
            .read_message(&msg2_buf[..msg2_len], &mut recv_payload2)
            .unwrap();
        assert_eq!(&recv_payload2[..p2_len], host_reply);
        assert!(client.is_handshake_finished());

        let sid_h = host.session_id().expect("host session id");
        let sid_c = client.session_id().expect("client session id");
        assert_ne!(sid_h, 0);
        assert_eq!(sid_h, sid_c);

        let keys_h = host.into_transport_keys().unwrap();
        let keys_c = client.into_transport_keys().unwrap();
        assert_eq!(keys_h.key_h2c.as_ref(), keys_c.key_h2c.as_ref());
        assert_eq!(keys_h.key_c2h.as_ref(), keys_c.key_c2h.as_ref());
        assert_ne!(keys_h.key_h2c.as_ref(), keys_h.key_c2h.as_ref());
        assert_eq!(keys_h.handshake_hash, keys_c.handshake_hash);
    }

    // Untrusted client MUST be rejected with CryptoError::UntrustedPeer without leaking payload.
    let mut rogue = NoiseIkSession::new_initiator(
        &rogue_client_kp,
        &host_kp.x25519_public_bytes(),
        CipherSuite::Aes256Gcm,
    )
    .unwrap();
    let mut host =
        NoiseIkSession::new_responder(&host_kp, CipherSuite::Aes256Gcm, &trust_store).unwrap();

    let mut msg1_buf = [0u8; 512];
    let msg1_len = rogue.write_message(b"secret-probe", &mut msg1_buf).unwrap();
    let mut out_payload = [0xAAu8; 64];
    let err = host.read_message(&msg1_buf[..msg1_len], &mut out_payload);
    assert!(matches!(err, Err(CryptoError::UntrustedPeer)));
    assert_eq!(out_payload, [0xAAu8; 64]);
    assert!(host.authenticated_peer().is_none());
    assert!(!host.is_handshake_finished());

    // Responder cannot continue writing Msg2 after untrusted rejection.
    let mut msg2_buf = [0u8; 256];
    assert!(host.write_message(b"nope", &mut msg2_buf).is_err());
}

#[test]
fn rekey_manager_dual_epoch_transition_accepts_out_of_order_packets() {
    let initial_key = [0x37u8; 32];
    let suite = CipherSuite::Aes256Gcm;
    let start_ms = 10_000u64;

    let mut tx_rekey = RekeyManager::new(suite, initial_key, start_ms).unwrap();
    let mut rx_rekey = RekeyManager::new(suite, initial_key, start_ms).unwrap();

    assert_eq!(tx_rekey.current_epoch(), 0);
    assert!(!tx_rekey.current_key_phase());
    assert!(!tx_rekey.should_rekey(start_ms + 1_000));
    assert!(tx_rekey.should_rekey(start_ms + REKEY_INTERVAL_SECS * 1000));

    // Encrypt packet seq=10 under epoch 0 (KEY_PHASE = false).
    let mut old_slot = PacketSlot::default();
    let old_hdr = OuterHeader {
        channel_type: ChannelId::VideoStream as u8,
        flags: (OuterFlags::ENCRYPTED | OuterFlags::DIR_H2C).bits(),
        hdr_ext: tx_rekey.current_epoch_low4() as u16,
        session_id: 0xDEAD_BEEF,
        packet_seq: 10,
    };
    let old_aad = encode_outer_header(&old_hdr);
    let old_pt = b"delayed-epoch-0-slice-payload";
    let old_nonce = build_implicit_nonce(true, 0, 10);
    prepare_slot_for_encrypt(&mut old_slot, &old_aad, old_pt).unwrap();
    let old_ct_len = tx_rekey
        .current_cipher()
        .encrypt_in_place(&mut old_slot, 12, old_pt.len(), &old_nonce)
        .unwrap();

    // Rotate both sides at t = 11_000ms -> epoch 1 (KEY_PHASE = true).
    let rotate_ms = 11_000u64;
    let new_epoch_tx = tx_rekey.rotate(rotate_ms).unwrap();
    let new_epoch_rx = rx_rekey.rotate(rotate_ms).unwrap();
    assert_eq!(new_epoch_tx, 1);
    assert_eq!(new_epoch_rx, 1);
    assert!(tx_rekey.current_key_phase());

    // Confirm HKDF-Expand derivation matches helper directly.
    let expected_k1 = derive_rekey_next(&initial_key, 1);
    assert_ne!(expected_k1.as_ref(), &initial_key);

    // Encrypt packet seq=11 under epoch 1 (KEY_PHASE = true).
    let mut new_slot = PacketSlot::default();
    let new_hdr = OuterHeader {
        channel_type: ChannelId::VideoStream as u8,
        flags: (OuterFlags::ENCRYPTED | OuterFlags::KEY_PHASE | OuterFlags::DIR_H2C).bits(),
        hdr_ext: tx_rekey.current_epoch_low4() as u16,
        session_id: 0xDEAD_BEEF,
        packet_seq: 11,
    };
    let new_aad = encode_outer_header(&new_hdr);
    let new_pt = b"fresh-epoch-1-slice-payload";
    let new_nonce = build_implicit_nonce(true, 1, 11);
    prepare_slot_for_encrypt(&mut new_slot, &new_aad, new_pt).unwrap();
    let new_ct_len = tx_rekey
        .current_cipher()
        .encrypt_in_place(&mut new_slot, 12, new_pt.len(), &new_nonce)
        .unwrap();

    // Packet seq=11 (epoch 1) arrives FIRST at t = 11_200ms.
    let (ep1, c1) = rx_rekey
        .select_rx_cipher(true, Some(1), rotate_ms + 200)
        .expect("epoch 1 active");
    assert_eq!(ep1, 1);
    let dec1 = c1
        .decrypt_in_place(&mut new_slot, 12, new_ct_len, &new_nonce)
        .unwrap();
    assert_eq!(
        &new_slot.buf[new_slot.payload_offset as usize..new_slot.payload_offset as usize + dec1],
        new_pt
    );

    // Delayed out-of-order packet seq=10 (epoch 0) arrives at t = 12_500ms (inside 2s window).
    let inside_window_ms = rotate_ms + (REKEY_TRANSITION_WINDOW_SECS * 1000) - 500;
    assert!(rx_rekey.has_active_previous_epoch(inside_window_ms));
    let (ep0, c0) = rx_rekey
        .select_rx_cipher(false, Some(0), inside_window_ms)
        .expect("epoch 0 still active during 2s transition window");
    assert_eq!(ep0, 0);
    let dec0 = c0
        .decrypt_in_place(&mut old_slot, 12, old_ct_len, &old_nonce)
        .unwrap();
    assert_eq!(
        &old_slot.buf[old_slot.payload_offset as usize..old_slot.payload_offset as usize + dec0],
        old_pt
    );

    // After 2-second transition window expires, old epoch is rejected and dropped.
    let after_window_ms = rotate_ms + REKEY_TRANSITION_WINDOW_SECS * 1000;
    assert!(rx_rekey.select_rx_cipher(false, Some(0), after_window_ms).is_none());
    rx_rekey.expire_previous_if_needed(after_window_ms);
    assert!(!rx_rekey.has_active_previous_epoch(after_window_ms));

    // Verify packet & byte threshold triggers.
    let mut byte_mgr = RekeyManager::new(suite, initial_key, 0).unwrap();
    byte_mgr.record_packet(REKEY_MAX_BYTES);
    assert!(byte_mgr.should_rekey(1));

    let mut pkt_mgr = RekeyManager::new(suite, initial_key, 0).unwrap();
    for _ in 0..10 {
        pkt_mgr.record_packet(1200);
    }
    assert!(!pkt_mgr.should_rekey(1));
    assert_eq!(REKEY_MAX_PACKETS, 1u64 << 30);
}

#[test]
fn aead_in_place_packet_slot_roundtrip_and_tamper_rejection() {
    let preferred = preferred_cipher_suite();
    assert!(matches!(
        preferred,
        CipherSuite::Aes256Gcm | CipherSuite::ChaCha20Poly1305
    ));

    let key32 = [0x9Au8; 32];
    let nonce = build_implicit_nonce(true, 7, 12345);
    let aad = encode_outer_header(&OuterHeader {
        channel_type: ChannelId::VideoStream as u8,
        flags: (OuterFlags::ENCRYPTED | OuterFlags::DIR_H2C).bits(),
        hdr_ext: 7,
        session_id: 0x1234_5678,
        packet_seq: 12345,
    });

    for suite in [
        CipherSuite::Aes256Gcm,
        CipherSuite::ChaCha20Poly1305,
        CipherSuite::Aes128Gcm,
    ] {
        let cipher = ZbAeadCipher::from_key32(suite, &key32).unwrap();
        assert_eq!(cipher.suite(), suite);

        // Test empty payload, typical slice, and maximum 1408-byte payload.
        for pt_len in [0usize, 128, PACKET_MAX_PAYLOAD_BYTES] {
            let plaintext: Vec<u8> = (0..pt_len).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
            let mut slot = PacketSlot::default();
            prepare_slot_for_encrypt(&mut slot, &aad, &plaintext).unwrap();

            let ct_with_tag = cipher
                .encrypt_in_place(&mut slot, aad.len(), pt_len, &nonce)
                .unwrap();
            assert_eq!(ct_with_tag, pt_len + AEAD_TAG_BYTES);
            assert_eq!(slot.total_wire_len as usize, aad.len() + pt_len + AEAD_TAG_BYTES);

            let wire = slot_wire_bytes(&slot, aad.len()).unwrap();
            assert_eq!(wire.len(), aad.len() + pt_len + AEAD_TAG_BYTES);
            assert_eq!(&wire[..aad.len()], &aad);

            if pt_len > 0 {
                let off = slot.payload_offset as usize;
                assert_ne!(&slot.buf[off..off + pt_len], plaintext.as_slice());
            }

            // Tampering AAD MUST fail authentication.
            let mut aad_tampered = slot;
            aad_tampered.buf[aad_tampered.payload_offset as usize - 1] ^= 0x01;
            assert!(matches!(
                cipher.decrypt_in_place(&mut aad_tampered, aad.len(), ct_with_tag, &nonce),
                Err(CryptoError::AuthFailed)
            ));

            // Tampering tag MUST fail authentication.
            let mut tag_tampered = slot;
            let tag_idx = tag_tampered.payload_offset as usize + pt_len + AEAD_TAG_BYTES - 1;
            tag_tampered.buf[tag_idx] ^= 0x80;
            assert!(matches!(
                cipher.decrypt_in_place(&mut tag_tampered, aad.len(), ct_with_tag, &nonce),
                Err(CryptoError::AuthFailed)
            ));

            // Tampering ciphertext MUST fail authentication.
            if pt_len > 0 {
                let mut ct_tampered = slot;
                ct_tampered.buf[ct_tampered.payload_offset as usize] ^= 0x04;
                assert!(matches!(
                    cipher.decrypt_in_place(&mut ct_tampered, aad.len(), ct_with_tag, &nonce),
                    Err(CryptoError::AuthFailed)
                ));
            }

            // Wrong nonce MUST fail authentication.
            let wrong_nonce = build_implicit_nonce(false, 7, 12345);
            let mut wrong_nonce_slot = slot;
            assert!(matches!(
                cipher.decrypt_in_place(&mut wrong_nonce_slot, aad.len(), ct_with_tag, &wrong_nonce),
                Err(CryptoError::AuthFailed)
            ));

            // Authentic packet decrypts in-place back to exact original plaintext.
            let dec_len = cipher
                .decrypt_in_place(&mut slot, aad.len(), ct_with_tag, &nonce)
                .unwrap();
            assert_eq!(dec_len, pt_len);
            let off = slot.payload_offset as usize;
            assert_eq!(&slot.buf[off..off + dec_len], plaintext.as_slice());
        }
    }
}

#[test]
fn anti_replay_two_phase_blocks_forged_dos_and_handles_out_of_order_and_wrap() {
    let key = [0x55u8; 32];
    let cipher = ZbAeadCipher::new(CipherSuite::Aes256Gcm, &key).unwrap();
    let mut tracker = AntiReplayTracker::new();

    // Helper to build an encrypted PacketSlot for sequence `seq`.
    let make_encrypted_slot = |seq: u64, payload: &[u8]| -> (PacketSlot, usize, [u8; 12]) {
        let hdr = OuterHeader {
            channel_type: ChannelId::VideoStream as u8,
            flags: (OuterFlags::ENCRYPTED | OuterFlags::DIR_H2C).bits(),
            hdr_ext: 0,
            session_id: 77,
            packet_seq: seq as u32,
        };
        let aad = encode_outer_header(&hdr);
        let nonce = build_implicit_nonce(true, 0, seq);
        let mut slot = PacketSlot::default();
        prepare_slot_for_encrypt(&mut slot, &aad, payload).unwrap();
        let ct_len = cipher
            .encrypt_in_place(&mut slot, aad.len(), payload.len(), &nonce)
            .unwrap();
        (slot, ct_len, nonce)
    };

    // 1. Accept initial packet seq = 0, then reject replay of seq = 0.
    let (mut slot0, ct0, n0) = make_encrypted_slot(0, b"pkt-0");
    let slot0_replay = slot0;
    assert_eq!(
        tracker.decrypt_and_commit(&cipher, &mut slot0, 12, ct0, &n0, 0).unwrap(),
        5
    );
    assert_eq!(tracker.highest_seq(), 0);
    let mut replay0 = slot0_replay;
    assert!(matches!(
        tracker.decrypt_and_commit(&cipher, &mut replay0, 12, ct0, &n0, 0),
        Err(CryptoError::ReplayRejected(0))
    ));

    // 2. Forged high-seq DoS attack (seq = 0xFFFF_FF00 with corrupted AEAD tag):
    //    pre_check passes (read-only), AEAD rejects, highest_seq MUST stay 0!
    let forged_seq = 0xFFFF_FF00u64;
    let (mut forged_slot, forged_ct, forged_nonce) = make_encrypted_slot(forged_seq, b"dos");
    // Corrupt authentication tag so AEAD fails.
    forged_slot.buf[forged_slot.payload_offset as usize + forged_ct - 1] ^= 0xFF;
    let snapshot_before = *tracker.window();
    assert!(tracker.pre_check(forged_seq));
    assert!(matches!(
        tracker.decrypt_and_commit(
            &cipher,
            &mut forged_slot,
            12,
            forged_ct,
            &forged_nonce,
            forged_seq
        ),
        Err(CryptoError::AuthFailed)
    ));
    assert_eq!(*tracker.window(), snapshot_before);
    assert_eq!(tracker.highest_seq(), 0);

    // 3. Legitimate packet seq = 100 advances window; out-of-order seq = 95 & seq = 1 accepted;
    //    duplicate seq = 95 rejected; seq = 200 shifts window so seq = 72 is expired, seq = 73 accepted.
    let (mut slot100, ct100, n100) = make_encrypted_slot(100, b"pkt-100");
    tracker
        .decrypt_and_commit(&cipher, &mut slot100, 12, ct100, &n100, 100)
        .unwrap();
    assert_eq!(tracker.highest_seq(), 100);

    let (mut slot95, ct95, n95) = make_encrypted_slot(95, b"pkt-95");
    let slot95_dup = slot95;
    tracker
        .decrypt_and_commit(&cipher, &mut slot95, 12, ct95, &n95, 95)
        .unwrap();
    let mut dup95 = slot95_dup;
    assert!(matches!(
        tracker.decrypt_and_commit(&cipher, &mut dup95, 12, ct95, &n95, 95),
        Err(CryptoError::ReplayRejected(95))
    ));

    let (mut slot200, ct200, n200) = make_encrypted_slot(200, b"pkt-200");
    tracker
        .decrypt_and_commit(&cipher, &mut slot200, 12, ct200, &n200, 200)
        .unwrap();
    assert_eq!(tracker.highest_seq(), 200);
    assert!(!tracker.pre_check(72)); // 200 - 72 == 128 -> outside 128-bit window
    assert!(tracker.pre_check(73)); // 200 - 73 == 127 -> oldest valid bit in window

    let (mut slot73, ct73, n73) = make_encrypted_slot(73, b"pkt-73");
    tracker
        .decrypt_and_commit(&cipher, &mut slot73, 12, ct73, &n73, 73)
        .unwrap();
    assert!(!tracker.pre_check(73));

    // 4. 32-bit -> 64-bit sequence expansion across 2^32 wraparound.
    assert_eq!(expand_seq_64(0, 0), 0);
    assert_eq!(expand_seq_64(0xFFFF_FFFE, 2), 0x1_0000_0002);
    assert_eq!(expand_seq_64(0xFFFF_FFFF, 0), 0x1_0000_0000);
    assert_eq!(expand_seq_64(0x1_0000_0002, 0xFFFF_FFFE), 0xFFFF_FFFE);
    assert_eq!(expand_seq_64(0x1_0000_0000, 0xFFFF_FFFF), 0xFFFF_FFFF);
}

#[test]
fn punch_probe_hmac_blake2s_128_sign_verify_and_tamper_rejection() {
    let punch_key = [0xABu8; 32];
    let wrong_key = [0xACu8; 32];

    let mut pkt = PunchProbePacket {
        channel_type: ChannelId::PunchProbe as u8,
        msg_kind: 1,
        tier_hint: 4,
        flags: 0x01,
        candidate_id: 42,
        tx_ts_us32: 0x1122_3344,
        session_token: 0xCAFE_BABE,
        hmac_tag: [0u8; 16],
    };

    sign_punch_probe(&punch_key, &mut pkt);
    assert_ne!(pkt.hmac_tag, [0u8; 16]);
    assert!(verify_punch_probe(&punch_key, &pkt));
    assert!(!verify_punch_probe(&wrong_key, &pkt));

    // Mutate every single field and confirm HMAC rejects tampering.
    let mut t1 = pkt;
    t1.channel_type ^= 0x01;
    assert!(!verify_punch_probe(&punch_key, &t1));

    let mut t2 = pkt;
    t2.msg_kind = 2;
    assert!(!verify_punch_probe(&punch_key, &t2));

    let mut t3 = pkt;
    t3.tier_hint = 3;
    assert!(!verify_punch_probe(&punch_key, &t3));

    let mut t4 = pkt;
    t4.flags ^= 0x02;
    assert!(!verify_punch_probe(&punch_key, &t4));

    let mut t5 = pkt;
    t5.candidate_id ^= 1;
    assert!(!verify_punch_probe(&punch_key, &t5));

    let mut t6 = pkt;
    t6.tx_ts_us32 = t6.tx_ts_us32.wrapping_add(1);
    assert!(!verify_punch_probe(&punch_key, &t6));

    let mut t7 = pkt;
    t7.session_token ^= 0x0001_0000;
    assert!(!verify_punch_probe(&punch_key, &t7));

    let mut t8 = pkt;
    t8.hmac_tag[15] ^= 0x01;
    assert!(!verify_punch_probe(&punch_key, &t8));
}
