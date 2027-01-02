use std::f32::consts::TAU;
use zb_audio::{
    build_audio_codec_flags, has_embedded_fec, interleaved_samples, is_dtx_frame,
    pack_audio_packet, parse_duration_from_flags, samples_per_channel, unpack_audio_packet,
    AudioFrameDuration, AudioJitterSync, AudioPacketizer, AudioStreamConfig, LowDelayAudioCodec,
    OpusStreamCodec, WsolaSyncController, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ,
    AV_SYNC_TOLERANCE_MS, WAN_P2P_FLOOR_LOSS_PERMILLE,
};
use zb_proto::{AudioPacketHeader, PathProfile, PACKET_MAX_PAYLOAD_BYTES};

/// Generate interleaved 48 kHz stereo sine wave (left = `freq_l`, right = `freq_r`).
fn gen_stereo_sine(
    start_sample: usize,
    frames_per_ch: usize,
    freq_l: f32,
    freq_r: f32,
    amp: f32,
    out: &mut [f32],
) {
    let sr = AUDIO_SAMPLE_RATE_HZ as f32;
    for i in 0..frames_per_ch {
        let t = (start_sample + i) as f32 / sr;
        out[i * 2] = (TAU * freq_l * t).sin() * amp;
        out[i * 2 + 1] = (TAU * freq_r * t).sin() * amp;
    }
}

/// Compute Signal-to-Noise Ratio in dB between `reference` and `decoded`.
fn compute_snr_db(reference: &[f32], decoded: &[f32]) -> f32 {
    assert_eq!(reference.len(), decoded.len());
    let mut sig_pow = 0.0f64;
    let mut err_pow = 0.0f64;
    for (&r, &d) in reference.iter().zip(decoded.iter()) {
        let rf = r as f64;
        let df = d as f64;
        sig_pow += rf * rf;
        let e = rf - df;
        err_pow += e * e;
    }
    if err_pow <= 1.0e-18 {
        return 120.0;
    }
    (10.0 * (sig_pow / err_pow).log10()) as f32
}

/// Compute Pearson correlation coefficient between `a` and `b`.
fn compute_correlation(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = (na * nb).sqrt();
    if denom <= 1.0e-18 {
        return 0.0;
    }
    (dot / denom) as f32
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / samples.len() as f64).sqrt() as f32
}

#[test]
fn roundtrip_440hz_stereo_quality_all_durations() {
    for duration in [
        AudioFrameDuration::Ms2_5,
        AudioFrameDuration::Ms5,
        AudioFrameDuration::Ms10,
    ] {
        let cfg = AudioStreamConfig {
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_duration: duration,
            bitrate_kbps: 128,
            enable_inband_fec: true,
            enable_dtx: true,
        };
        let mut enc = LowDelayAudioCodec::new(cfg).expect("valid encoder config");
        let mut dec = LowDelayAudioCodec::new(cfg).expect("valid decoder config");

        let n_ch = samples_per_channel(duration);
        let n_interleaved = interleaved_samples(duration);

        let mut in_pcm = vec![0.0f32; n_interleaved];
        let mut encoded = vec![0u8; PACKET_MAX_PAYLOAD_BYTES];
        let mut out_pcm = vec![0.0f32; n_interleaved];

        let mut all_ref = Vec::new();
        let mut all_dec = Vec::new();

        // Stream 20 consecutive frames (~50..200 ms) of 440 Hz L / 660 Hz R stereo sine.
        for frame_idx in 0..20 {
            gen_stereo_sine(frame_idx * n_ch, n_ch, 440.0, 660.0, 0.75, &mut in_pcm);
            let enc_len = enc
                .encode_f32(&in_pcm, &mut encoded)
                .expect("encode should succeed");
            assert!(enc_len > 2, "active tone must not trigger DTX");
            assert!(
                enc_len < n_interleaved * 4,
                "encoded payload must compress raw f32 PCM"
            );

            let dec_samples = dec
                .decode_f32(Some(&encoded[..enc_len]), &mut out_pcm, false)
                .expect("decode should succeed");
            assert_eq!(dec_samples, n_interleaved);

            all_ref.extend_from_slice(&in_pcm);
            all_dec.extend_from_slice(&out_pcm);
        }

        let snr = compute_snr_db(&all_ref, &all_dec);
        let corr = compute_correlation(&all_ref, &all_dec);
        assert!(
            snr > 28.0,
            "duration {duration:?}: expected SNR > 28 dB on 440/660 Hz stereo sine, got {snr:.2} dB"
        );
        assert!(
            corr > 0.998,
            "duration {duration:?}: expected correlation > 0.998, got {corr:.6}"
        );
    }
}

#[test]
fn roundtrip_high_frequency_subband_signal() {
    let cfg = AudioStreamConfig {
        frame_duration: AudioFrameDuration::Ms5,
        bitrate_kbps: 128,
        enable_inband_fec: false,
        enable_dtx: false,
        ..AudioStreamConfig::default()
    };
    let mut enc = LowDelayAudioCodec::new(cfg).unwrap();
    let mut dec = LowDelayAudioCodec::new(cfg).unwrap();

    let n_ch = samples_per_channel(cfg.frame_duration);
    let n_interleaved = interleaved_samples(cfg.frame_duration);
    let mut in_pcm = vec![0.0f32; n_interleaved];
    let mut encoded = [0u8; PACKET_MAX_PAYLOAD_BYTES];
    let mut out_pcm = vec![0.0f32; n_interleaved];

    let mut all_ref = Vec::new();
    let mut all_dec = Vec::new();

    // Mix 440 Hz + 14 kHz to exercise both low-band DPCM and high-band lifting residual.
    for frame_idx in 0..10 {
        let sr = AUDIO_SAMPLE_RATE_HZ as f32;
        for i in 0..n_ch {
            let t = (frame_idx * n_ch + i) as f32 / sr;
            in_pcm[i * 2] = 0.5 * (TAU * 440.0 * t).sin() + 0.3 * (TAU * 14_000.0 * t).sin();
            in_pcm[i * 2 + 1] = 0.5 * (TAU * 880.0 * t).sin() + 0.25 * (TAU * 15_500.0 * t).sin();
        }
        let enc_len = enc.encode_f32(&in_pcm, &mut encoded).unwrap();
        let dec_len = dec
            .decode_f32(Some(&encoded[..enc_len]), &mut out_pcm, false)
            .unwrap();
        assert_eq!(dec_len, n_interleaved);
        all_ref.extend_from_slice(&in_pcm);
        all_dec.extend_from_slice(&out_pcm);
    }

    let corr = compute_correlation(&all_ref, &all_dec);
    assert!(
        corr > 0.95,
        "high-frequency composite stereo signal correlation should be > 0.95, got {corr:.4}"
    );
}

#[test]
fn path_profile_adaptation_lan_vs_wan_p2p() {
    let mut codec = LowDelayAudioCodec::default();

    // LAN -> 5 ms, loss floor 0%.
    codec
        .adapt_to_path_profile(PathProfile::Lan { fec_ratio_pct: 0 })
        .unwrap();
    assert_eq!(codec.config().frame_duration, AudioFrameDuration::Ms5);
    codec.update_loss_hint(0).unwrap();
    assert_eq!(codec.effective_loss_permille(), 0);
    assert_eq!(codec.recommended_red_count(), 0);

    // WAN P2P -> 10 ms + forced In-Band FEC + floor loss hint >= 5% (50 permille).
    let mut cfg = codec.config();
    cfg.enable_inband_fec = false;
    codec.configure(&cfg).unwrap();

    codec
        .adapt_to_path_profile(PathProfile::WanP2p {
            jitter_buffer_min_ms: 2,
            jitter_buffer_max_ms: 15,
            enable_ltr_frames: true,
            enable_opus_fec: true,
            nat_keepalive_sec: 15,
        })
        .unwrap();
    assert_eq!(codec.config().frame_duration, AudioFrameDuration::Ms10);
    assert!(codec.config().enable_inband_fec);
    assert!(codec.effective_loss_permille() >= WAN_P2P_FLOOR_LOSS_PERMILLE);

    // Even when network reports 1% loss (10 permille), WAN P2P keeps >= 5% floor.
    codec.update_loss_hint(10).unwrap();
    assert_eq!(
        codec.effective_loss_permille(),
        WAN_P2P_FLOOR_LOSS_PERMILLE
    );
    assert_eq!(codec.recommended_red_count(), 1);

    // Higher loss (12% = 120 permille) raises loss hint and RED count to 2.
    codec.update_loss_hint(120).unwrap();
    assert_eq!(codec.effective_loss_permille(), 120);
    assert_eq!(codec.recommended_red_count(), 2);
}

#[test]
fn dtx_silence_suppression_after_400ms() {
    let cfg = AudioStreamConfig {
        frame_duration: AudioFrameDuration::Ms10,
        enable_dtx: true,
        enable_inband_fec: true,
        ..AudioStreamConfig::default()
    };
    let mut enc = LowDelayAudioCodec::new(cfg).unwrap();
    let mut dec = LowDelayAudioCodec::new(cfg).unwrap();

    let n_ch = samples_per_channel(cfg.frame_duration);
    let n_interleaved = interleaved_samples(cfg.frame_duration);
    let silence = vec![0.0f32; n_interleaved];
    let mut encoded = [0u8; PACKET_MAX_PAYLOAD_BYTES];
    let mut out_pcm = vec![0.0f32; n_interleaved];

    // First 39 frames = 390 ms of silence: DTX must NOT trigger yet.
    for frame in 0..39 {
        let len = enc.encode_f32(&silence, &mut encoded).unwrap();
        assert!(
            !enc.is_dtx_active(),
            "frame {frame} ({} ms) should not enter DTX before 400 ms",
            (frame + 1) * 10
        );
        assert!(len > 2);
    }

    // 40th frame reaches 400 ms -> enters DTX and emits exact 2-byte comfort-noise frame.
    let dtx_len = enc.encode_f32(&silence, &mut encoded).unwrap();
    assert_eq!(dtx_len, 2, "DTX comfort-noise frame must be 2 bytes");
    assert!(enc.is_dtx_active());
    assert!(enc.should_transmit_dtx_keepalive());
    assert!(is_dtx_frame(&encoded[..dtx_len]));

    // Decode 2B DTX frame -> near-zero silence / comfort noise.
    let dec_samples = dec
        .decode_f32(Some(&encoded[..dtx_len]), &mut out_pcm, false)
        .unwrap();
    assert_eq!(dec_samples, n_interleaved);
    assert!(rms(&out_pcm) < 2.0e-4);

    // Subsequent silent frame stays in DTX (2B) and suppresses keepalive until next 400ms mark.
    let next_dtx_len = enc.encode_f32(&silence, &mut encoded).unwrap();
    assert_eq!(next_dtx_len, 2);
    assert!(!enc.should_transmit_dtx_keepalive());

    // Instant wakeup when active audio resumes.
    let mut tone = vec![0.0f32; n_interleaved];
    gen_stereo_sine(0, n_ch, 440.0, 440.0, 0.7, &mut tone);
    let active_len = enc.encode_f32(&tone, &mut encoded).unwrap();
    assert!(!enc.is_dtx_active());
    assert!(active_len > 2);
    let dec_active = dec
        .decode_f32(Some(&encoded[..active_len]), &mut out_pcm, false)
        .unwrap();
    assert_eq!(dec_active, n_interleaved);
    assert!(compute_correlation(&tone, &out_pcm) > 0.99);
}

#[test]
fn inband_fec_recovery_and_plc_fadeout_concealment() {
    let mut enc = LowDelayAudioCodec::default();
    let mut dec = LowDelayAudioCodec::default();
    let wan_profile = PathProfile::WanP2p {
        jitter_buffer_min_ms: 2,
        jitter_buffer_max_ms: 15,
        enable_ltr_frames: true,
        enable_opus_fec: true,
        nat_keepalive_sec: 15,
    };
    enc.adapt_to_path_profile(wan_profile).unwrap();
    dec.adapt_to_path_profile(wan_profile).unwrap();

    let n_ch = samples_per_channel(AudioFrameDuration::Ms10);
    let n_interleaved = interleaved_samples(AudioFrameDuration::Ms10);

    // Encode 6 consecutive 10 ms frames of 440 Hz stereo sine wave.
    let mut orig_frames = Vec::new();
    let mut encoded_packets = Vec::new();
    for idx in 0..6 {
        let mut pcm = vec![0.0f32; n_interleaved];
        gen_stereo_sine(idx * n_ch, n_ch, 440.0, 440.0, 0.75, &mut pcm);
        let mut pkt = vec![0u8; PACKET_MAX_PAYLOAD_BYTES];
        let len = enc.encode_f32(&pcm, &mut pkt).unwrap();
        pkt.truncate(len);
        if idx >= 1 {
            assert!(
                has_embedded_fec(&pkt),
                "WanP2p packet {idx} must carry embedded In-Band FEC"
            );
        }
        orig_frames.push(pcm);
        encoded_packets.push(pkt);
    }

    let mut out_pcm = vec![0.0f32; n_interleaved];

    // Decode frames 0..=2 normally to prime decoder history.
    for pkt in encoded_packets.iter().take(3) {
        let n = dec.decode_f32(Some(pkt), &mut out_pcm, false).unwrap();
        assert_eq!(n, n_interleaved);
    }

    // Simulate loss of packet 3; packet 4 arrives -> recover frame 3 using In-Band FEC!
    let fec_n = dec
        .decode_f32(Some(&encoded_packets[4]), &mut out_pcm, true)
        .unwrap();
    assert_eq!(fec_n, n_interleaved);
    let fec_corr = compute_correlation(&orig_frames[3], &out_pcm);
    let fec_snr = compute_snr_db(&orig_frames[3], &out_pcm);
    assert!(
        fec_corr > 0.96,
        "In-Band FEC recovered frame 3 correlation must be > 0.96, got {fec_corr:.4}"
    );
    assert!(
        fec_snr > 14.0,
        "In-Band FEC recovered frame 3 SNR must be > 14 dB, got {fec_snr:.2} dB"
    );

    // Now decode frame 4 normally.
    let norm_n = dec
        .decode_f32(Some(&encoded_packets[4]), &mut out_pcm, false)
        .unwrap();
    assert_eq!(norm_n, n_interleaved);
    assert!(compute_correlation(&orig_frames[4], &out_pcm) > 0.995);

    // Now simulate 6 consecutive lost packets without FEC (pure waveform-extrapolation PLC).
    let mut plc_rms_series = Vec::new();
    for streak in 1..=6 {
        let n = dec.decode_f32(None, &mut out_pcm, false).unwrap();
        assert_eq!(n, n_interleaved);
        assert_eq!(dec.plc_loss_streak(), streak);
        assert!(
            out_pcm.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "PLC samples must remain finite and bounded"
        );
        plc_rms_series.push(rms(&out_pcm));
    }

    // First concealed frame must carry substantial extrapolated waveform energy (not silence).
    assert!(
        plc_rms_series[0] > 0.35,
        "first PLC frame should extrapolate periodic waveform, got rms {:.4}",
        plc_rms_series[0]
    );
    // Progressive fade-out across consecutive losses down to silence on streak 6.
    for w in plc_rms_series.windows(2) {
        assert!(
            w[1] <= w[0],
            "PLC RMS must monotonically fade out: {plc_rms_series:?}"
        );
    }
    assert!(
        plc_rms_series[5] < 1.0e-5,
        "6th consecutive PLC frame must mute to silence, got {:.6}",
        plc_rms_series[5]
    );

    // Recover smoothly when packet 5 arrives.
    let rec_n = dec
        .decode_f32(Some(&encoded_packets[5]), &mut out_pcm, false)
        .unwrap();
    assert_eq!(rec_n, n_interleaved);
    assert_eq!(dec.plc_loss_streak(), 0);
    assert!(compute_correlation(&orig_frames[5], &out_pcm) > 0.98);
}

#[test]
fn packetizer_red_cnt_0_to_2_and_double_loss_recovery() {
    let cfg = AudioStreamConfig {
        frame_duration: AudioFrameDuration::Ms5,
        enable_inband_fec: true,
        enable_dtx: false,
        ..AudioStreamConfig::default()
    };
    let mut enc = LowDelayAudioCodec::new(cfg).unwrap();
    let mut dec = LowDelayAudioCodec::new(cfg).unwrap();
    let mut packetizer = AudioPacketizer::new(2);

    let n_ch = samples_per_channel(cfg.frame_duration);
    let n_interleaved = interleaved_samples(cfg.frame_duration);

    let mut raw_pcm = Vec::new();
    let mut wire_packets = Vec::new();
    let mut coded_buf = [0u8; 640];

    for seq in 0..5u32 {
        let mut pcm = vec![0.0f32; n_interleaved];
        gen_stereo_sine(seq as usize * n_ch, n_ch, 440.0, 554.37, 0.7, &mut pcm);
        let coded_len = enc.encode_f32(&pcm, &mut coded_buf).unwrap();

        let flags = build_audio_codec_flags(
            cfg.frame_duration,
            is_dtx_frame(&coded_buf[..coded_len]),
            has_embedded_fec(&coded_buf[..coded_len]),
            true,
        );
        let mut wire = vec![0u8; PACKET_MAX_PAYLOAD_BYTES];
        let ts_us = seq as u64 * 5_000;
        let wire_len = packetizer
            .packetize(ts_us, flags, &coded_buf[..coded_len], &mut wire)
            .unwrap();
        wire.truncate(wire_len);

        let parsed = unpack_audio_packet(&wire).unwrap();
        assert_eq!(parsed.header.frame_seq, seq);
        assert_eq!(parsed.header.capture_ts_us, ts_us);
        assert_eq!(
            parse_duration_from_flags(parsed.header.codec_flags),
            Some(AudioFrameDuration::Ms5)
        );
        let expected_red = (seq as usize).min(2);
        assert_eq!(parsed.redundant_count(), expected_red);

        raw_pcm.push(pcm);
        wire_packets.push(wire);
    }

    // Drop packets 2 and 3; packet 4 carries both frame 3 (red 0) and frame 2 (red 1)!
    let p4 = unpack_audio_packet(&wire_packets[4]).unwrap();
    assert_eq!(p4.redundant_count(), 2);

    let mut out_pcm = vec![0.0f32; n_interleaved];
    // Recover frame 2 from red_frame(1).
    dec.decode_f32(Some(p4.redundant_frame(1).unwrap()), &mut out_pcm, false)
        .unwrap();
    assert!(compute_correlation(&raw_pcm[2], &out_pcm) > 0.998);

    // Recover frame 3 from red_frame(0).
    dec.decode_f32(Some(p4.redundant_frame(0).unwrap()), &mut out_pcm, false)
        .unwrap();
    assert!(compute_correlation(&raw_pcm[3], &out_pcm) > 0.998);

    // Decode frame 4 primary.
    dec.decode_f32(Some(p4.primary), &mut out_pcm, false)
        .unwrap();
    assert!(compute_correlation(&raw_pcm[4], &out_pcm) > 0.998);

    // Verify direct pack_audio_packet roundtrip with explicit header.
    let hdr = AudioPacketHeader {
        capture_ts_us: 123_456,
        frame_seq: 99,
        payload_len: 4,
        codec_flags: build_audio_codec_flags(AudioFrameDuration::Ms2_5, false, false, true),
        red_cnt: 1,
    };
    let mut direct_buf = [0u8; 64];
    let n = pack_audio_packet(&hdr, &[1, 2, 3, 4], &[&[9, 8, 7]], &mut direct_buf).unwrap();
    assert_eq!(n, 16 + 4 + 2 + 3);
    let parsed = unpack_audio_packet(&direct_buf[..n]).unwrap();
    assert_eq!(parsed.header, hdr);
    assert_eq!(parsed.primary, &[1, 2, 3, 4]);
    assert_eq!(parsed.redundant_frame(0), Some(&[9, 8, 7][..]));
    assert_eq!(parsed.redundant_frame(1), None);
}

#[test]
fn jitter_sync_profile_targets_and_no_wait_empty_pop() {
    let mut sync = AudioJitterSync::new(PathProfile::Lan { fec_ratio_pct: 0 });
    assert!((sync.target_jitter_ms() - 2.0).abs() < 0.01);
    assert_eq!(sync.min_jitter_ms(), 0.0);
    assert_eq!(sync.max_jitter_ms(), 4.0);

    // Video-First No-Wait: popping from empty buffer returns 0 immediately.
    let mut out = [0.0f32; 480];
    assert_eq!(sync.pop_synced_pcm(10_000, &mut out), 0);

    // Switch to WanP2p -> 2..15 ms dynamic target adapting to jitter variance.
    sync.update_path_profile(PathProfile::WanP2p {
        jitter_buffer_min_ms: 2,
        jitter_buffer_max_ms: 15,
        enable_ltr_frames: true,
        enable_opus_fec: true,
        nat_keepalive_sec: 15,
    });
    assert!(sync.target_jitter_ms() >= 2.0 && sync.target_jitter_ms() <= 15.0);

    let initial_target = sync.target_jitter_ms();
    let frame = vec![0.1f32; 960]; // 10 ms
    // Inject irregular capture timestamp jitter (+/- 4 ms) to verify adaptive expansion.
    let jittered_ts = [
        0u64, 14_000, 20_000, 34_500, 41_000, 55_000, 62_000, 76_000,
    ];
    for &ts in &jittered_ts {
        sync.push_audio_frame(ts, &frame).unwrap();
        let _ = sync.pop_synced_pcm(ts, &mut out);
    }
    assert!(
        sync.target_jitter_ms() > initial_target,
        "WanP2p target jitter should expand under jitter variance ({initial_target:.2} -> {:.2})",
        sync.target_jitter_ms()
    );
    assert!(sync.target_jitter_ms() <= 15.0);
}

#[test]
fn jitter_sync_wsola_compression_pulls_lag_within_15ms() {
    let mut sync = AudioJitterSync::new(PathProfile::WanP2p {
        jitter_buffer_min_ms: 2,
        jitter_buffer_max_ms: 15,
        enable_ltr_frames: true,
        enable_opus_fec: true,
        nat_keepalive_sec: 15,
    });

    let frame_ch = 480; // 10 ms
    let frame_interleaved = frame_ch * 2;
    let mut in_pcm = vec![0.0f32; frame_interleaved];
    let mut out_pcm = vec![0.0f32; frame_interleaved];

    // Pre-fill 40 ms of 440 Hz audio (ts 0..40 ms) so audio lags video by 35 ms.
    for i in 0..4usize {
        gen_stereo_sine(i * frame_ch, frame_ch, 440.0, 440.0, 0.7, &mut in_pcm);
        sync.push_audio_frame(i as u64 * 10_000, &in_pcm).unwrap();
    }

    // Stream 120 frames (1.2 seconds): video clock is initially 35 ms ahead of audio head.
    let mut sample_cursor = 4 * frame_ch;
    for step in 0..120usize {
        let push_ts_us = (4 + step) as u64 * 10_000;
        gen_stereo_sine(sample_cursor, frame_ch, 440.0, 440.0, 0.7, &mut in_pcm);
        sample_cursor += frame_ch;
        sync.push_audio_frame(push_ts_us, &in_pcm).unwrap();

        let video_clock_us = 35_000 + step as u64 * 10_000;
        let written = sync.pop_synced_pcm(video_clock_us, &mut out_pcm);
        assert_eq!(written, frame_interleaved);
        assert!(out_pcm.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    assert!(
        sync.wsola_compress_events() > 0,
        "WSOLA compression must engage when audio lags video by 35 ms"
    );
    assert_eq!(
        sync.dropped_frames_total(),
        0,
        "lag < 60 ms must be corrected smoothly via WSOLA without dropping frames"
    );
    assert!(
        sync.current_av_drift_ms().abs() <= AV_SYNC_TOLERANCE_MS,
        "after WSOLA compression, A/V drift must be within +/-15 ms, got {:.2} ms",
        sync.current_av_drift_ms()
    );
}

#[test]
fn jitter_sync_wsola_expansion_pulls_early_audio_within_15ms() {
    let mut sync = AudioJitterSync::new(PathProfile::WanP2p {
        jitter_buffer_min_ms: 2,
        jitter_buffer_max_ms: 15,
        enable_ltr_frames: true,
        enable_opus_fec: true,
        nat_keepalive_sec: 15,
    });

    let frame_ch = 480; // 10 ms
    let frame_interleaved = frame_ch * 2;
    let mut in_pcm = vec![0.0f32; frame_interleaved];
    let mut out_pcm = vec![0.0f32; frame_interleaved];

    // Prime history with 2 frames aligned at 100 ms.
    let base_ts_us = 100_000u64;
    for i in 0..2usize {
        gen_stereo_sine(i * frame_ch, frame_ch, 440.0, 440.0, 0.7, &mut in_pcm);
        sync.push_audio_frame(base_ts_us + i as u64 * 10_000, &in_pcm)
            .unwrap();
    }
    let _ = sync.pop_synced_pcm(base_ts_us, &mut out_pcm);

    // Simulate audio running 25 ms AHEAD of video clock (negative lag = -25 ms).
    // Video advances steadily while WSOLA stretches audio smoothly to realign inside +/-15 ms.
    let mut sample_cursor = 2 * frame_ch;
    for step in 0..160usize {
        let push_ts_us = base_ts_us + (2 + step) as u64 * 10_000;
        gen_stereo_sine(sample_cursor, frame_ch, 440.0, 440.0, 0.7, &mut in_pcm);
        sample_cursor += frame_ch;
        sync.push_audio_frame(push_ts_us, &in_pcm).unwrap();

        // Video clock lags behind audio head by ~25 ms initially.
        let video_clock_us = (base_ts_us - 15_000) + step as u64 * 10_000;
        let written = sync.pop_synced_pcm(video_clock_us, &mut out_pcm);
        assert_eq!(written, frame_interleaved);
        assert!(out_pcm.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    assert!(
        sync.wsola_expand_events() > 0,
        "WSOLA expansion must engage when audio is ahead of video"
    );
    assert!(
        sync.current_av_drift_ms().abs() <= AV_SYNC_TOLERANCE_MS,
        "after WSOLA expansion, A/V drift must be within +/-15 ms, got {:.2} ms",
        sync.current_av_drift_ms()
    );
}

#[test]
fn jitter_sync_fast_drop_recovery_over_60ms_lag() {
    let mut sync = AudioJitterSync::new(PathProfile::Lan { fec_ratio_pct: 0 });

    let frame_ch = 480; // 10 ms
    let frame_interleaved = frame_ch * 2;
    let mut in_pcm = vec![0.0f32; frame_interleaved];
    let mut out_pcm = vec![0.0f32; frame_interleaved];

    // Push 100 ms of buffered audio (capture_ts: 0..100 ms).
    for i in 0..10usize {
        gen_stereo_sine(i * frame_ch, frame_ch, 440.0, 440.0, 0.6, &mut in_pcm);
        sync.push_audio_frame(i as u64 * 10_000, &in_pcm).unwrap();
    }
    assert!((sync.buffered_ms() - 100.0).abs() < 0.1);

    // Video clock is at 90 ms -> audio head (0 ms) lags video by 90 ms > 60 ms threshold!
    let written = sync.pop_synced_pcm(90_000, &mut out_pcm);
    assert_eq!(written, frame_interleaved);
    assert!(
        sync.dropped_frames_total() >= 3_800,
        "expected fast-drop of >= ~80 ms stale PCM, dropped only {} frames",
        sync.dropped_frames_total()
    );
    assert!(
        sync.current_av_drift_ms().abs() <= AV_SYNC_TOLERANCE_MS,
        "post-drop A/V drift must immediately realign within +/-15 ms, got {:.2} ms",
        sync.current_av_drift_ms()
    );

    // If the entire buffer is >60ms stale (video jumps far ahead to 500 ms), flush all stale audio.
    let written_stale = sync.pop_synced_pcm(500_000, &mut out_pcm);
    assert_eq!(written_stale, 0);
    assert_eq!(sync.buffered_frames(), 0);
}

#[test]
fn jitter_sync_crystal_clock_drift_stays_within_15ms_without_drops() {
    // Simulate a +1500 ppm clock drift over 5 seconds (7.5 ms total drift) on LAN 5 ms frames.
    let mut sync = AudioJitterSync::new(PathProfile::Lan { fec_ratio_pct: 0 });
    let frame_ch = 240; // 5 ms
    let frame_interleaved = frame_ch * 2;
    let mut in_pcm = vec![0.0f32; frame_interleaved];
    let mut out_pcm = vec![0.0f32; frame_interleaved];

    // Prime 2 ms target buffer.
    let prime_ch = 96; // 2 ms
    let mut prime_pcm = vec![0.0f32; prime_ch * 2];
    gen_stereo_sine(0, prime_ch, 440.0, 440.0, 0.5, &mut prime_pcm);
    sync.push_audio_frame(0, &prime_pcm).unwrap();

    let mut sample_cursor = prime_ch;
    for step in 0..1000usize {
        // Host audio clock runs slightly slower than video clock (+1500 ppm drift).
        let audio_ts_us = 2_000 + step as u64 * 5_000;
        gen_stereo_sine(sample_cursor, frame_ch, 440.0, 440.0, 0.5, &mut in_pcm);
        sample_cursor += frame_ch;
        sync.push_audio_frame(audio_ts_us, &in_pcm).unwrap();

        let video_clock_us = ((step + 1) as f64 * 5_000.0 * 1.0015).round() as u64;
        let n = sync.pop_synced_pcm(video_clock_us, &mut out_pcm);
        assert_eq!(n, frame_interleaved);
        assert!(
            sync.current_av_drift_ms().abs() <= AV_SYNC_TOLERANCE_MS,
            "step {step}: drift {:.2} ms exceeded +/-15 ms",
            sync.current_av_drift_ms()
        );
    }

    assert_eq!(sync.dropped_frames_total(), 0);
    assert!(sync.wsola_compress_events() > 0);
}

#[test]
fn codec_rejects_invalid_configurations_and_loss_hints() {
    let bad_sr = AudioStreamConfig {
        sample_rate: 44_100,
        ..AudioStreamConfig::default()
    };
    assert!(LowDelayAudioCodec::new(bad_sr).is_err());

    let bad_ch = AudioStreamConfig {
        channels: 1,
        ..AudioStreamConfig::default()
    };
    assert!(LowDelayAudioCodec::new(bad_ch).is_err());

    let bad_br = AudioStreamConfig {
        bitrate_kbps: 8,
        ..AudioStreamConfig::default()
    };
    assert!(LowDelayAudioCodec::new(bad_br).is_err());

    let mut codec = LowDelayAudioCodec::default();
    assert!(codec.update_loss_hint(1001).is_err());
    assert!(codec.encode_f32(&[0.0; 10], &mut [0u8; 512]).is_err());
}

#[test]
fn bidirectional_mic_uplink_0x02_mono_stereo_loss_recovery_and_pcm16_roundtrip() {
    use zb_audio::{
        f32_stereo_to_pcm16_le, is_mic_uplink_flags, mono_to_interleaved_stereo,
        pcm16_le_to_f32_stereo, stereo_to_mono, AudioUplinkPipeline, AudioUplinkReceiver,
        AUDIO_FLAG_MIC_UPLINK,
    };

    // 1. PCM16 LE <-> f32 stereo helpers (mono & stereo)
    let mut mono_in = vec![0.0f32; 480];
    for (i, s) in mono_in.iter_mut().enumerate() {
        *s = (TAU * 440.0 * (i as f32) / 48_000.0).sin() * 0.65;
    }
    let mut stereo_buf = vec![0.0f32; 960];
    assert_eq!(mono_to_interleaved_stereo(&mono_in, &mut stereo_buf).unwrap(), 960);
    let mut pcm16_mono = vec![0u8; 960];
    assert_eq!(f32_stereo_to_pcm16_le(&stereo_buf, 1, &mut pcm16_mono).unwrap(), 960);
    let mut stereo_back = vec![0.0f32; 960];
    assert_eq!(pcm16_le_to_f32_stereo(1, &pcm16_mono, &mut stereo_back).unwrap(), 960);
    let mut mono_back = vec![0.0f32; 480];
    assert_eq!(stereo_to_mono(&stereo_back, &mut mono_back).unwrap(), 480);
    assert!(compute_correlation(&mono_in, &mono_back) > 0.9999);

    // 2. End-to-end 0x02 WAN microphone uplink pipeline with 10ms mono frames + 1 dropped packet.
    let wan = PathProfile::default();
    let mut tx = AudioUplinkPipeline::new(wan, AudioFrameDuration::Ms10).expect("tx uplink");
    let mut rx = AudioUplinkReceiver::new(wan, AudioFrameDuration::Ms10).expect("rx uplink");
    let mut pkt = [0u8; PACKET_MAX_PAYLOAD_BYTES];
    let mut dec_stereo = [0.0f32; 960];
    let mut ref_signal = Vec::new();
    let mut dec_signal = Vec::new();

    for frame_idx in 0..20usize {
        let mut mono_frame = [0.0f32; 480];
        for (i, sample) in mono_frame.iter_mut().enumerate() {
            let sample_pos = frame_idx * 480 + i;
            *sample = (TAU * 440.0 * (sample_pos as f32) / 48_000.0).sin() * 0.7;
        }
        let ts_us = (frame_idx as u64) * 10_000;
        let pkt_len = tx
            .encode_and_packetize_f32(1, &mono_frame, ts_us, &mut pkt)
            .expect("encode uplink");
        let parsed = unpack_audio_packet(&pkt[..pkt_len]).expect("unpack uplink");
        assert!(is_mic_uplink_flags(parsed.header.codec_flags));
        assert_ne!(parsed.header.codec_flags & AUDIO_FLAG_MIC_UPLINK, 0);

        // Drop packet #8 on the wire; packet #9 carries redundant frame #8 (WAN red_cnt=1)!
        if frame_idx == 8 {
            continue;
        }
        let (n_out, is_uplink) = rx
            .decode_uplink_packet(&pkt[..pkt_len], true, &mut dec_stereo)
            .expect("decode uplink");
        assert!(is_uplink);
        assert_eq!(n_out, 960);
        if frame_idx >= 10 {
            ref_signal.extend_from_slice(&mono_frame);
            let mut m = [0.0f32; 480];
            stereo_to_mono(&dec_stereo, &mut m).unwrap();
            dec_signal.extend_from_slice(&m);
        }
    }
    assert_eq!(rx.recovered_frames(), 1, "dropped frame #8 must recover from redundant frame");
    assert_eq!(rx.packets_decoded(), 19);
    let corr = compute_correlation(&ref_signal, &dec_signal);
    assert!(corr > 0.90, "decoded 440Hz uplink voice correlation too low: {corr}");
}
