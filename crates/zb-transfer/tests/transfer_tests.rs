use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zb_net::NetworkPathEvent;
use zb_proto::{ControlFrameType, ControlStreamHeader, NetPathType, PathProfile};
use zb_transfer::{
    ClipboardFormat, ClipboardOffer, ClipboardPeerTransport, ClipboardSyncEngine,
    ClipboardWireMessage, ControlStreamPacketizer, ControlStreamReassembler,
    DefaultClipboardSyncEngine, DefaultFileTransferEngine, EgressPriority, EgressScheduler,
    FILE_STREAM_ID_BASE, FileChunkMeta, FileChunkSink, FileTransferEngine, FileTransferMeta,
    FileWireFrame, MAX_BITMAP_FILE_BYTES, MAX_CLIPBOARD_IMAGE_BYTES, MAX_TRANSFER_BYTES,
    MAX_TRANSFER_CHUNKS, PeerClipboardWireTransport, PeerFileTransferSink, SlidingWindowReceiver,
    SlidingWindowSender, TRANSFER_CHUNK_SIZE, TransferBitmap, TransferError,
    WAN_CONTENTION_PAUSE_US, WAN_MIN_TRANSFER_BPS, WAN_TRANSFER_BANDWIDTH_CAP_RATIO,
    build_file_transfer_meta, compute_bulk_cap_bps, compute_file_blake3, compute_total_chunks,
    encode_control_segment, resolve_safe_destination, sanitize_relative_path, staging_paths,
};

// ============================================================================
// 1. Path Sanitization, Traversal Hard-Block & Symlink Escape Tests
// ============================================================================

#[test]
fn path_guard_blocks_traversal_absolute_unc_drive_and_control_chars() {
    let blocked_cases = [
        "",
        "../etc/passwd",
        "foo/../../bar",
        "a/b/../../../secret",
        "..\\windows\\system32",
        "foo\\..\\..\\bar",
        "/etc/passwd",
        "\\Windows\\System32\\cmd.exe",
        "\\\\server\\share\\payload.exe",
        "//server/share/payload.exe",
        "C:\\Windows\\System32\\drivers\\etc\\hosts",
        "C:/Windows/System32",
        "D:relative.txt",
        "dir/file\0name.txt",
        "dir/bad\nchar.txt",
        "dir/bad\x1fchar.txt",
        ".",
        "./",
        "..",
        ".. ",
        "...",
        "   ",
    ];

    for raw in blocked_cases {
        let res = sanitize_relative_path(raw);
        assert!(
            matches!(res, Err(TransferError::PathTraversalBlocked(_))),
            "expected PathTraversalBlocked for {raw:?}, got {res:?}"
        );
    }
}

#[test]
fn path_guard_sanitizes_reserved_names_illegal_chars_and_trailing_dots_spaces() {
    assert_eq!(sanitize_relative_path("CON.txt").unwrap(), "_CON.txt");
    assert_eq!(sanitize_relative_path("con").unwrap(), "_con");
    assert_eq!(sanitize_relative_path("sub/NUL.tar.gz").unwrap(), "sub/_NUL.tar.gz");
    assert_eq!(sanitize_relative_path("COM1.log").unwrap(), "_COM1.log");
    assert_eq!(sanitize_relative_path("LPT9").unwrap(), "_LPT9");
    assert_eq!(sanitize_relative_path("AUX .txt").unwrap(), "_AUX .txt");

    assert_eq!(
        sanitize_relative_path("reports/q1<2026>:final|\"v1\"?*.pdf").unwrap(),
        "reports/q1_2026__final__v1___.pdf"
    );
    assert_eq!(
        sanitize_relative_path("folder /file.txt...   ").unwrap(),
        "folder/file.txt"
    );
    assert_eq!(
        sanitize_relative_path("nested\\win\\style/path.bin").unwrap(),
        "nested/win/style/path.bin"
    );
}

#[cfg(unix)]
#[test]
fn path_guard_blocks_symlink_and_dangling_symlink_escapes() {
    use std::os::unix::fs::symlink;

    let root_dir = TempDir::new().unwrap();
    let outside_dir = TempDir::new().unwrap();

    // Symlink pointing to an existing directory outside root.
    let escape_link = root_dir.path().join("escape_dir");
    symlink(outside_dir.path(), &escape_link).unwrap();

    let err = resolve_safe_destination(root_dir.path(), "escape_dir/pwned.txt").unwrap_err();
    assert!(matches!(err, TransferError::PathTraversalBlocked(_)));

    // Dangling symlink pointing to a non-existent file outside root.
    let dangling_link = root_dir.path().join("dangling_file");
    symlink(outside_dir.path().join("new_evil.txt"), &dangling_link).unwrap();

    let err2 = resolve_safe_destination(root_dir.path(), "dangling_file").unwrap_err();
    assert!(matches!(err2, TransferError::PathTraversalBlocked(_)));

    // Legitimate nested file inside root succeeds and remains strictly under canonical root.
    let safe = resolve_safe_destination(root_dir.path(), "safe/subdir/hello.txt").unwrap();
    let canonical_root = std::fs::canonicalize(root_dir.path()).unwrap();
    assert!(safe.starts_with(&canonical_root));
    assert!(safe.ends_with("safe/subdir/hello.txt"));
}

// ============================================================================
// 2. Bidirectional Clipboard Sync, Echo Suppression, 32MB Cap & Lazy Fetch
// ============================================================================

#[tokio::test]
async fn clipboard_enforces_32mb_cap_and_binary_wire_roundtrip() {
    let engine = DefaultClipboardSyncEngine::new(None);

    // Exactly 32 MB is permitted.
    let exact_limit_offer = ClipboardOffer {
        clip_seq: 1,
        format: ClipboardFormat::PngImage,
        byte_len: MAX_CLIPBOARD_IMAGE_BYTES as u64,
        blake3_hash: [0xAB; 32],
        inline_preview: None,
    };
    assert!(engine.handle_remote_offer(exact_limit_offer.clone()).await.unwrap());

    // Compact binary wire roundtrip (confirming binary tag 0x01, not JSON '{').
    let encoded = ClipboardWireMessage::Offer(exact_limit_offer.clone())
        .encode()
        .unwrap();
    assert_eq!(encoded[0], 0x01);
    assert_ne!(encoded[0], b'{');
    let decoded = ClipboardWireMessage::decode(&encoded).unwrap();
    assert_eq!(decoded, ClipboardWireMessage::Offer(exact_limit_offer));

    // 32 MB + 1 byte is rejected on local change, remote offer, and prepare_local_payload.
    let oversized_len = MAX_CLIPBOARD_IMAGE_BYTES + 1;
    let oversized_offer = ClipboardOffer {
        clip_seq: 2,
        format: ClipboardFormat::PngImage,
        byte_len: oversized_len as u64,
        blake3_hash: [0xCD; 32],
        inline_preview: None,
    };

    let err_local = engine
        .on_local_clipboard_changed(oversized_offer.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        err_local,
        TransferError::ClipboardTooLarge { len, max }
            if len == oversized_len && max == MAX_CLIPBOARD_IMAGE_BYTES
    ));

    let err_remote = engine.handle_remote_offer(oversized_offer).await.unwrap_err();
    assert!(matches!(
        err_remote,
        TransferError::ClipboardTooLarge { len, max }
            if len == oversized_len && max == MAX_CLIPBOARD_IMAGE_BYTES
    ));

    let err_prepare = engine
        .prepare_local_payload(ClipboardFormat::PngImage, vec![0u8; oversized_len])
        .unwrap_err();
    assert!(matches!(
        err_prepare,
        TransferError::ClipboardTooLarge { len, max }
            if len == oversized_len && max == MAX_CLIPBOARD_IMAGE_BYTES
    ));
}

#[tokio::test]
async fn clipboard_bidirectional_echo_suppression_prevents_ping_pong_loops() {
    let peer_a = Arc::new(DefaultClipboardSyncEngine::new(None));
    let peer_b = Arc::new(DefaultClipboardSyncEngine::new(None));
    peer_a.set_transport(Some(Arc::new(PeerClipboardWireTransport::new(Arc::clone(
        &peer_b,
    )))));
    peer_b.set_transport(Some(Arc::new(PeerClipboardWireTransport::new(Arc::clone(
        &peer_a,
    )))));

    // 1. User copies text on Peer A -> broadcast to Peer B.
    let text_a = b"ZeroBound ultra-low latency clipboard".to_vec();
    let offer_a = peer_a
        .prepare_local_payload(ClipboardFormat::Utf8Text, text_a.clone())
        .unwrap();
    peer_a.on_local_clipboard_changed(offer_a.clone()).await.unwrap();
    assert_eq!(peer_a.drain_outbound_offers().len(), 1);
    assert!(peer_b.get_remote_offer(offer_a.clip_seq).is_some());

    // 2. Peer B writes the remote text to its OS clipboard, causing OS to fire
    //    `on_local_clipboard_changed` with a brand-new local OS sequence number but identical hash.
    let os_echo_offer_b = ClipboardOffer {
        clip_seq: 999,
        format: ClipboardFormat::Utf8Text,
        byte_len: text_a.len() as u64,
        blake3_hash: offer_a.blake3_hash,
        inline_preview: Some(text_a),
    };
    peer_b
        .on_local_clipboard_changed(os_echo_offer_b)
        .await
        .unwrap();

    // Echo MUST be silently suppressed: Peer B emits 0 outbound offers, no ping-pong back to A!
    assert_eq!(peer_b.drain_outbound_offers().len(), 0);
    assert!(peer_b.suppressed_echo_count() >= 1);

    // 3. Now user legitimately copies HTML on Peer B -> syncs to Peer A.
    let html_b = b"<b>Remote Reply</b>".to_vec();
    let offer_b = peer_b
        .prepare_local_payload(ClipboardFormat::Html, html_b.clone())
        .unwrap();
    peer_b.on_local_clipboard_changed(offer_b.clone()).await.unwrap();
    assert_eq!(peer_b.drain_outbound_offers().len(), 1);
    assert!(peer_a.get_remote_offer(offer_b.clip_seq).is_some());

    // 4. Peer A's OS echoes back Peer B's HTML -> suppressed on Peer A as well!
    let os_echo_offer_a = ClipboardOffer {
        clip_seq: 777,
        format: ClipboardFormat::Html,
        byte_len: html_b.len() as u64,
        blake3_hash: offer_b.blake3_hash,
        inline_preview: Some(html_b),
    };
    peer_a
        .on_local_clipboard_changed(os_echo_offer_a)
        .await
        .unwrap();
    assert_eq!(peer_a.drain_outbound_offers().len(), 0);
    assert!(peer_a.suppressed_echo_count() >= 1);
}

struct TamperingClipboardTransport {
    inner: Arc<PeerClipboardWireTransport>,
}

#[async_trait::async_trait]
impl ClipboardPeerTransport for TamperingClipboardTransport {
    async fn send_wire_offer(&self, encoded_offer: Vec<u8>) -> Result<(), TransferError> {
        self.inner.send_wire_offer(encoded_offer).await
    }

    async fn fetch_wire_payload(&self, encoded_request: Vec<u8>) -> Result<Vec<u8>, TransferError> {
        let mut resp = self.inner.fetch_wire_payload(encoded_request).await?;
        // Corrupt the last payload byte in transit.
        if let Some(last) = resp.last_mut() {
            *last ^= 0xFF;
        }
        Ok(resp)
    }
}

#[tokio::test]
async fn clipboard_lazy_fetch_transfers_zero_bytes_until_paste_and_verifies_blake3() {
    let peer_a = Arc::new(DefaultClipboardSyncEngine::new(None));
    let peer_b = Arc::new(DefaultClipboardSyncEngine::new(None));
    peer_a.set_transport(Some(Arc::new(PeerClipboardWireTransport::new(Arc::clone(
        &peer_b,
    )))));
    peer_b.set_transport(Some(Arc::new(PeerClipboardWireTransport::new(Arc::clone(
        &peer_a,
    )))));

    // 256 KB PNG image on Peer A.
    let png_payload: Vec<u8> = (0..(256 * 1024)).map(|i| ((i * 31) & 0xFF) as u8).collect();
    let offer = peer_a
        .prepare_local_payload(ClipboardFormat::PngImage, png_payload.clone())
        .unwrap();
    assert!(offer.inline_preview.is_none());

    peer_a.on_local_clipboard_changed(offer.clone()).await.unwrap();

    // Offer received on Peer B, but ZERO payload fetch has occurred yet (Lazy Fetch!).
    assert!(peer_b.get_remote_offer(offer.clip_seq).is_some());
    assert_eq!(peer_b.remote_fetch_count(), 0);

    // User triggers paste on Peer B -> payload fetched on demand and verified with BLAKE3.
    let fetched = peer_b.fetch_remote_payload(offer.clip_seq).await.unwrap();
    assert_eq!(fetched, png_payload);
    assert_eq!(peer_b.remote_fetch_count(), 1);

    // Subsequent paste hits local cache without another network fetch.
    let fetched_again = peer_b.fetch_remote_payload(offer.clip_seq).await.unwrap();
    assert_eq!(fetched_again, png_payload);
    assert_eq!(peer_b.remote_fetch_count(), 1);

    // Verify tampered payload during lazy fetch is rejected with HashMismatch.
    let peer_c = Arc::new(DefaultClipboardSyncEngine::new(None));
    let tamper_transport = Arc::new(TamperingClipboardTransport {
        inner: Arc::new(PeerClipboardWireTransport::new(Arc::clone(&peer_a))),
    });
    peer_c.set_transport(Some(tamper_transport));
    assert!(peer_c.handle_remote_offer(offer.clone()).await.unwrap());

    let err = peer_c.fetch_remote_payload(offer.clip_seq).await.unwrap_err();
    assert!(matches!(err, TransferError::HashMismatch { chunk_idx: 0 }));
}

// ============================================================================
// 3. 64 KB BLAKE3 Resumable File Transfer, Power-Loss Resume, Tamper & 0-Byte
// ============================================================================

struct InterruptingFileSink {
    receiver: Arc<DefaultFileTransferEngine>,
    fail_after_chunks: u32,
    forwarded: AtomicU32,
}

#[async_trait::async_trait]
impl FileChunkSink for InterruptingFileSink {
    async fn on_offer(
        &self,
        meta: &FileTransferMeta,
    ) -> Result<Option<TransferBitmap>, TransferError> {
        let init = self.receiver.begin_receive(meta.clone())?;
        if init.resumed_from_disk {
            Ok(Some(init.bitmap))
        } else {
            Ok(None)
        }
    }

    async fn send_chunk(&self, chunk: FileChunkMeta, data: &[u8]) -> Result<(), TransferError> {
        let count = self.forwarded.fetch_add(1, Ordering::SeqCst);
        if count >= self.fail_after_chunks {
            return Err(TransferError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "simulated sudden power loss mid-transfer",
            )));
        }
        self.receiver.receive_chunk(chunk, data).await
    }

    async fn on_complete(
        &self,
        _transfer_id: u64,
        _file_blake3: [u8; 32],
    ) -> Result<(), TransferError> {
        Ok(())
    }
}

#[tokio::test]
async fn file_transfer_resumes_from_zbbitmap_after_mid_transfer_power_loss() {
    let src_dir = TempDir::new().unwrap();
    let dst_dir = TempDir::new().unwrap();

    // 9 full 64 KB chunks + 1 partial 17 KB chunk = 10 chunks total.
    let file_size = TRANSFER_CHUNK_SIZE * 9 + 17_321;
    let payload: Vec<u8> = (0..file_size).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
    let src_path = src_dir.path().join("archive.bin");
    std::fs::write(&src_path, &payload).unwrap();

    let meta = build_file_transfer_meta(42, "nested/dir/archive.bin", &src_path).unwrap();
    assert_eq!(meta.total_chunks, 10);
    assert_eq!(meta.total_bytes, file_size as u64);

    // Phase 1: Interrupt after 4 chunks (simulating receiver crash / power cut).
    {
        let receiver_1 = Arc::new(DefaultFileTransferEngine::new(
            dst_dir.path().to_path_buf(),
            None,
        ));
        let sink_1 = Arc::new(InterruptingFileSink {
            receiver: Arc::clone(&receiver_1),
            fail_after_chunks: 4,
            forwarded: AtomicU32::new(0),
        });
        let sender_1 = DefaultFileTransferEngine::new(src_dir.path().to_path_buf(), Some(sink_1));

        let err = sender_1.send_file(meta.clone(), &src_path).await.unwrap_err();
        assert!(matches!(err, TransferError::Io(_)));
    }

    // Verify final file does NOT exist yet, while `.zbpart` and `.zbbitmap` persist on disk.
    let final_dest = dst_dir.path().join("nested/dir/archive.bin");
    let part_dest = dst_dir
        .path()
        .join(format!("nested/dir/archive.bin.{:016x}.zbpart", meta.transfer_id));
    let bitmap_dest = dst_dir
        .path()
        .join(format!("nested/dir/archive.bin.{:016x}.zbbitmap", meta.transfer_id));
    assert!(!final_dest.exists());
    assert!(part_dest.exists());
    assert!(bitmap_dest.exists());

    let persisted_bitmap = TransferBitmap::load(&bitmap_dest).unwrap();
    assert_eq!(persisted_bitmap.completed_chunks(), 4);
    assert_eq!(persisted_bitmap.missing_chunks(), vec![4, 5, 6, 7, 8, 9]);

    // Phase 2: Fresh receiver & sender instances resume from `.zbbitmap` and only send remaining 6 chunks.
    let receiver_2 = Arc::new(DefaultFileTransferEngine::new(
        dst_dir.path().to_path_buf(),
        None,
    ));
    let sink_2 = Arc::new(PeerFileTransferSink::new(Arc::clone(&receiver_2)));
    let sender_2 = DefaultFileTransferEngine::new(src_dir.path().to_path_buf(), Some(sink_2));

    sender_2.send_file(meta.clone(), &src_path).await.unwrap();

    // Critical resume assertion: ONLY the 6 missing chunks were transmitted!
    assert_eq!(sender_2.sent_chunks_for(meta.transfer_id), 6);

    // Final file exists atomically with matching BLAKE3; staging files are cleaned up.
    assert!(final_dest.exists());
    assert!(!part_dest.exists());
    assert!(!bitmap_dest.exists());

    let (dst_len, dst_hash) = compute_file_blake3(&final_dest).unwrap();
    assert_eq!(dst_len, meta.total_bytes);
    assert_eq!(dst_hash, meta.file_blake3);
    assert_eq!(std::fs::read(&final_dest).unwrap(), payload);
}

#[tokio::test]
async fn file_transfer_rejects_tampered_chunk_and_handles_zero_byte_files() {
    let src_dir = TempDir::new().unwrap();
    let dst_dir = TempDir::new().unwrap();

    // Part A: 0-byte empty file must transfer cleanly without ever calling Mmap::map.
    let empty_src = src_dir.path().join("empty.txt");
    std::fs::write(&empty_src, []).unwrap();
    let empty_meta = build_file_transfer_meta(100, "zero/empty.txt", &empty_src).unwrap();
    assert_eq!(empty_meta.total_bytes, 0);
    assert_eq!(empty_meta.total_chunks, 0);

    let receiver = Arc::new(DefaultFileTransferEngine::new(
        dst_dir.path().to_path_buf(),
        None,
    ));
    let sink = Arc::new(PeerFileTransferSink::new(Arc::clone(&receiver)));
    let sender = DefaultFileTransferEngine::new(src_dir.path().to_path_buf(), Some(sink));

    sender
        .send_file(empty_meta.clone(), &empty_src)
        .await
        .unwrap();
    let empty_dst = dst_dir.path().join("zero/empty.txt");
    assert!(empty_dst.exists());
    assert_eq!(std::fs::metadata(&empty_dst).unwrap().len(), 0);
    assert_eq!(sender.sent_chunks_for(empty_meta.transfer_id), 0);

    // Part B: Tampered single chunk returns HashMismatch and permits clean retransmission.
    let data_src = src_dir.path().join("verify.bin");
    let content = vec![0x5Au8; TRANSFER_CHUNK_SIZE * 2 + 1234];
    std::fs::write(&data_src, &content).unwrap();
    let meta = build_file_transfer_meta(101, "verify.bin", &data_src).unwrap();
    assert_eq!(meta.total_chunks, 3);

    receiver.begin_receive(meta.clone()).unwrap();

    // Deliver chunk 0 validly.
    let c0 = &content[0..TRANSFER_CHUNK_SIZE];
    receiver
        .receive_chunk(
            FileChunkMeta {
                transfer_id: 101,
                chunk_idx: 0,
                chunk_len: c0.len() as u32,
                chunk_blake3: *blake3::hash(c0).as_bytes(),
            },
            c0,
        )
        .await
        .unwrap();

    // Tamper 1 byte in chunk 1 -> must fail with HashMismatch { chunk_idx: 1 }.
    let c1_valid = &content[TRANSFER_CHUNK_SIZE..TRANSFER_CHUNK_SIZE * 2];
    let mut c1_corrupt = c1_valid.to_vec();
    c1_corrupt[512] ^= 0x01;
    let err = receiver
        .receive_chunk(
            FileChunkMeta {
                transfer_id: 101,
                chunk_idx: 1,
                chunk_len: c1_valid.len() as u32,
                chunk_blake3: *blake3::hash(c1_valid).as_bytes(),
            },
            &c1_corrupt,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, TransferError::HashMismatch { chunk_idx: 1 }));

    // Deliver chunk 2 out-of-order, then valid chunk 1 -> completes & verifies whole-file BLAKE3!
    let c2 = &content[TRANSFER_CHUNK_SIZE * 2..];
    receiver
        .receive_chunk(
            FileChunkMeta {
                transfer_id: 101,
                chunk_idx: 2,
                chunk_len: c2.len() as u32,
                chunk_blake3: *blake3::hash(c2).as_bytes(),
            },
            c2,
        )
        .await
        .unwrap();

    // SACK should show base_chunk_idx = 1 and bit 0 set (chunk 2 selectively ACKed!).
    assert_eq!(receiver.current_receive_sack(101), Some((1, 0b1)));

    receiver
        .receive_chunk(
            FileChunkMeta {
                transfer_id: 101,
                chunk_idx: 1,
                chunk_len: c1_valid.len() as u32,
                chunk_blake3: *blake3::hash(c1_valid).as_bytes(),
            },
            c1_valid,
        )
        .await
        .unwrap();

    let final_path = dst_dir.path().join("verify.bin");
    assert!(final_path.exists());
    assert_eq!(std::fs::read(&final_path).unwrap(), content);
}

#[test]
fn control_stream_packetizer_reassembles_out_of_order_and_sliding_window_handles_sack_rto_cancel() {
    // 1. Out-of-order `0x04` ControlStreamHeader segmentation & reassembly.
    let chunk_data = vec![0xA5u8; 4096];
    let frame = FileWireFrame::ChunkData {
        meta: FileChunkMeta {
            transfer_id: 7,
            chunk_idx: 2,
            chunk_len: chunk_data.len() as u32,
            chunk_blake3: *blake3::hash(&chunk_data).as_bytes(),
        },
        data: chunk_data,
    };

    let mut packetizer = ControlStreamPacketizer::new(FILE_STREAM_ID_BASE);
    let mut segments = packetizer.packetize_frame(&frame, 0, 64).unwrap();
    assert!(segments.len() >= 4);

    // Reverse delivery order to exercise out-of-order reassembly.
    segments.reverse();
    let mut reassembler = ControlStreamReassembler::new(FILE_STREAM_ID_BASE);
    let mut decoded_frames = Vec::new();
    for seg in &segments {
        decoded_frames.extend(reassembler.push_segment(seg).unwrap());
    }
    assert_eq!(decoded_frames, vec![frame]);

    // 2. SlidingWindowSender + SlidingWindowReceiver: SACK, RTO retransmit, and cancellation.
    let t0 = Instant::now();
    let rto = Duration::from_millis(50);
    let mut tx = SlidingWindowSender::new(5, 4, rto, None).unwrap();
    let mut rx = SlidingWindowReceiver::new(5, None).unwrap();

    assert_eq!(tx.next_chunk_to_send(t0).unwrap(), Some(0));
    assert_eq!(tx.next_chunk_to_send(t0).unwrap(), Some(1));
    assert_eq!(tx.next_chunk_to_send(t0).unwrap(), Some(2));
    assert_eq!(tx.next_chunk_to_send(t0).unwrap(), Some(3));
    // Window full (4 in flight).
    assert_eq!(tx.next_chunk_to_send(t0).unwrap(), None);

    // Chunk 1 dropped; chunks 0, 2, 3 arrive out of order.
    let _ = rx.on_chunk_received(0).unwrap();
    let _ = rx.on_chunk_received(2).unwrap();
    let (base, sack_mask) = rx.on_chunk_received(3).unwrap();
    assert_eq!(base, 1);
    assert_eq!(sack_mask, 0b11); // chunks 2 and 3 SACKed

    tx.on_sack(base, sack_mask).unwrap();
    // Chunk 4 can now enter the window.
    assert_eq!(tx.next_chunk_to_send(t0).unwrap(), Some(4));

    // After RTO elapses, chunk 1 is prioritized for retransmission.
    let t1 = t0 + Duration::from_millis(60);
    assert_eq!(tx.next_chunk_to_send(t1).unwrap(), Some(1));
    assert_eq!(tx.retransmit_count_total(), 1);

    // Cancel transfer -> subsequent operations return TransferError::Cancelled.
    tx.cancel();
    assert!(matches!(
        tx.next_chunk_to_send(t1),
        Err(TransferError::Cancelled)
    ));
}

// ============================================================================
// 4. Strict Priority Preemption, WAN 30% Cap & Video Jitter < 0.8 ms Gate
// ============================================================================

#[test]
fn egress_scheduler_enforces_strict_priority_and_wan_30pct_bandwidth_cap() {
    let wan_profile = PathProfile::default();
    assert!(matches!(wan_profile, PathProfile::WanP2p { .. }));

    // est = 5 MB/s, media = 2 MB/s -> spare = 3 MB/s -> 30% = 900 KB/s.
    let cap = compute_bulk_cap_bps(wan_profile, 5_000_000, 2_000_000, 1.0);
    assert_eq!(cap, 900_000);
    assert!(cap <= ((5_000_000f64 * f64::from(WAN_TRANSFER_BANDWIDTH_CAP_RATIO)) as u64));

    // Heavy media usage leaving tiny spare -> floored at WAN_MIN_TRANSFER_BPS (64 KB/s).
    let floor_cap = compute_bulk_cap_bps(wan_profile, 2_000_000, 1_950_000, 1.0);
    assert_eq!(floor_cap, WAN_MIN_TRANSFER_BPS);

    // Total estimated bandwidth below 64 KB/s -> never exceeds est_bw_bps.
    let tiny_cap = compute_bulk_cap_bps(wan_profile, 32_768, 0, 1.0);
    assert_eq!(tiny_cap, 32_768);

    // Strict priority dequeue ordering: P0 > P1 > P2 > P3.
    let mut sched = EgressScheduler::new(wan_profile, 5_000_000, 2_000_000, 0);
    sched.enqueue(EgressPriority::P3BulkTransfer, 1200, 0, "bulk_0");
    sched.enqueue(EgressPriority::P2ControlAndClipboardOffer, 200, 0, "ctrl_0");
    sched.enqueue(EgressPriority::P1RealtimeMedia, 1200, 0, "video_0");
    sched.enqueue(EgressPriority::P0RealtimeInput, 64, 0, "input_0");

    assert_eq!(sched.dequeue_at(0).unwrap().payload, "input_0");
    assert_eq!(sched.dequeue_at(0).unwrap().payload, "video_0");
    assert_eq!(sched.dequeue_at(0).unwrap().payload, "ctrl_0");
    assert_eq!(sched.dequeue_at(0).unwrap().payload, "bulk_0");

    // Switching to LAN unlocks full non-media spare bandwidth.
    sched.update_path_profile(PathProfile::Lan { fec_ratio_pct: 5 }, 125_000_000, 10_000_000, 100);
    assert_eq!(sched.bulk_budget(100).bulk_cap_bps, 115_000_000);

    // LAN ΔRTT >= 1.5 ms triggers multiplicative decrease (* 0.5).
    sched.on_rtt_sample(2_000, false, 200);
    assert_eq!(sched.bulk_budget(200).bulk_cap_bps, 57_500_000);
}

#[test]
fn wan_p2p_bulk_transfer_converges_to_30pct_with_video_jitter_under_0_8ms() {
    let wan_profile = PathProfile::default();
    let link_bw_bps: u64 = 5_000_000; // 40 Mbps uplink (5 MB/s)
    let media_bw_bps: u64 = 2_000_000; // 16 Mbps video+audio (2 MB/s)
    let expected_cap_bps: u64 = 900_000; // 30% of 3 MB/s spare = 900 KB/s

    let mut sched: EgressScheduler<u64> =
        EgressScheduler::new(wan_profile, link_bw_bps, media_bw_bps, 0);
    assert_eq!(sched.bulk_budget(0).bulk_cap_bps, expected_cap_bps);

    // Simulate 2.0 seconds of serialized WAN uplink transmission at microsecond precision.
    let sim_duration_us: u64 = 2_000_000;
    let video_pkt_bytes: usize = 1200;
    let bulk_pkt_bytes: usize = 1200;
    // Video pacing cadence: 1200 B / 2_000_000 B/s = 600 us per video packet.
    let video_interval_us: u64 = 600;

    let mut next_video_enqueue_us: u64 = 0;
    let mut link_free_at_us: u64 = 0;
    let mut bulk_sent_bytes: u64 = 0;
    let mut video_sent_count: u64 = 0;
    let mut max_video_jitter_us: u64 = 0;

    // Keep P3 bulk queue continuously saturated to stress-test isolation.
    for seq in 0..4000u64 {
        sched.enqueue(EgressPriority::P3BulkTransfer, bulk_pkt_bytes, 0, seq);
    }

    let mut now_us: u64 = 0;
    while now_us < sim_duration_us {
        // Enqueue any video packets that arrived by `now_us`.
        while next_video_enqueue_us <= now_us && next_video_enqueue_us < sim_duration_us {
            sched.enqueue(
                EgressPriority::P1RealtimeMedia,
                video_pkt_bytes,
                next_video_enqueue_us,
                next_video_enqueue_us,
            );
            next_video_enqueue_us += video_interval_us;
        }

        if now_us >= link_free_at_us {
            if let Some(pkt) = sched.dequeue_at(now_us) {
                // Serialization delay on the 5 MB/s uplink: (bytes * 1e6) / link_bw_bps = 240 us.
                let tx_time_us = ((pkt.wire_bytes as u64) * 1_000_000).div_ceil(link_bw_bps);
                link_free_at_us = now_us + tx_time_us;

                match pkt.priority {
                    EgressPriority::P1RealtimeMedia => {
                        let jitter_us = now_us.saturating_sub(pkt.enqueue_us);
                        if jitter_us > max_video_jitter_us {
                            max_video_jitter_us = jitter_us;
                        }
                        video_sent_count += 1;
                    }
                    EgressPriority::P3BulkTransfer => {
                        bulk_sent_bytes += pkt.wire_bytes as u64;
                    }
                    _ => {}
                }
                continue;
            }
        }

        // Advance virtual clock to the next event (video arrival, link free, or P3 token ready).
        let mut next_event = sim_duration_us.min(next_video_enqueue_us);
        if link_free_at_us > now_us {
            next_event = next_event.min(link_free_at_us);
        } else if let Some(ready_us) = sched.next_ready_us(now_us) {
            if ready_us > now_us {
                next_event = next_event.min(ready_us);
            }
        }
        now_us = next_event.max(now_us + 1);
    }

    // 1. All video packets transmitted with worst-case queuing jitter strictly < 0.8 ms (800 us).
    assert!(video_sent_count > 3000);
    assert!(
        max_video_jitter_us < 800,
        "video send jitter {max_video_jitter_us} us exceeded 800 us (0.8 ms) gate"
    );

    // 2. Bulk transfer throughput strictly converges to ~900 KB/s (30% of spare bandwidth).
    let achieved_bulk_bps = bulk_sent_bytes * 1_000_000 / sim_duration_us;
    assert!(
        achieved_bulk_bps <= expected_cap_bps + 20_000,
        "bulk throughput {achieved_bulk_bps} B/s exceeded 30% WAN cap ({expected_cap_bps} B/s)"
    );
    assert!(
        achieved_bulk_bps >= (expected_cap_bps * 90) / 100,
        "bulk throughput {achieved_bulk_bps} B/s underutilized 30% WAN cap ({expected_cap_bps} B/s)"
    );
}

#[test]
fn file_transfer_engine_update_path_profile_updates_budget() {
    let dir = TempDir::new().unwrap();
    let engine = DefaultFileTransferEngine::new(PathBuf::from(dir.path()), None);

    engine.update_path_profile(PathProfile::default(), 10_000_000, 4_000_000);
    let wan_budget = engine.current_bandwidth_budget();
    assert_eq!(wan_budget.bulk_cap_bps, 1_800_000);

    engine.update_path_profile(PathProfile::Lan { fec_ratio_pct: 5 }, 125_000_000, 5_000_000);
    let lan_budget = engine.current_bandwidth_budget();
    assert_eq!(lan_budget.bulk_cap_bps, 120_000_000);
}

#[test]
fn network_path_event_pauses_bulk_during_zero_rtt_migration_and_resumes_after_window() {
    let mut sched: EgressScheduler<&str> =
        EgressScheduler::new(PathProfile::Lan { fec_ratio_pct: 5 }, 125_000_000, 0, 0);
    sched.enqueue(EgressPriority::P3BulkTransfer, 1200, 100, "bulk_migrating");
    sched.enqueue(EgressPriority::P1RealtimeMedia, 1200, 100, "video_migrating");

    let event = NetworkPathEvent {
        session_id: 1,
        old_path: NetPathType::LanDirect,
        new_path: NetPathType::WanStunConeP2p,
        active_profile: PathProfile::default(),
        peer_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)), 47990),
        rtt_us: 25_000,
        is_zero_rtt_migration: true,
    };

    sched.on_network_path_event(&event, 5_000_000, 2_000_000, 100);
    assert!(sched.bulk_budget(100).paused);

    // Realtime video is STILL immediately dequeued during migration pause!
    assert_eq!(sched.dequeue_at(100).unwrap().payload, "video_migrating");
    // Bulk traffic is paused during the 150ms migration window.
    assert!(sched.dequeue_at(100 + WAN_CONTENTION_PAUSE_US - 1).is_none());
    // After migration pause expires, bulk resumes at 30% WAN cap (900 KB/s).
    assert!(!sched.bulk_budget(100 + WAN_CONTENTION_PAUSE_US).paused);
    assert_eq!(
        sched.bulk_budget(100 + WAN_CONTENTION_PAUSE_US).bulk_cap_bps,
        900_000
    );
    assert_eq!(
        sched
            .dequeue_at(100 + WAN_CONTENTION_PAUSE_US + 5_000)
            .unwrap()
            .payload,
        "bulk_migrating"
    );
}

#[tokio::test]
async fn file_transfer_detects_whole_file_blake3_mismatch_and_respects_cancellation() {
    let dst_dir = TempDir::new().unwrap();
    let receiver = DefaultFileTransferEngine::new(dst_dir.path().to_path_buf(), None);

    // Construct a single-chunk transfer whose chunk hash is valid, but whose whole-file BLAKE3 is wrong.
    let chunk_bytes = vec![0x42u8; 4096];
    let bad_meta = FileTransferMeta {
        transfer_id: 500,
        sanitized_rel_path: "corrupt_whole.bin".to_string(),
        total_bytes: chunk_bytes.len() as u64,
        total_chunks: 1,
        file_blake3: [0xEE; 32], // mismatched whole-file digest
    };
    receiver.begin_receive(bad_meta).unwrap();

    let err = receiver
        .receive_chunk(
            FileChunkMeta {
                transfer_id: 500,
                chunk_idx: 0,
                chunk_len: chunk_bytes.len() as u32,
                chunk_blake3: *blake3::hash(&chunk_bytes).as_bytes(),
            },
            &chunk_bytes,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, TransferError::HashMismatch { chunk_idx: 0 }));
    // Corrupted file MUST NOT be atomically promoted to the final destination,
    // and corrupted `.zbpart` + `.zbbitmap` staging files MUST be cleaned up immediately.
    let final_path = dst_dir.path().join("corrupt_whole.bin");
    let (part_path, bitmap_path) = staging_paths(&final_path, 500).unwrap();
    assert!(!final_path.exists());
    assert!(!part_path.exists());
    assert!(!bitmap_path.exists());

    // Cancellation test: active transfer staging `.zbpart` & `.zbbitmap` are cleaned up immediately.
    let cancel_meta = FileTransferMeta {
        transfer_id: 600,
        sanitized_rel_path: "cancelled.bin".to_string(),
        total_bytes: (TRANSFER_CHUNK_SIZE * 2) as u64,
        total_chunks: 2,
        file_blake3: [0x11; 32],
    };
    let init = receiver.begin_receive(cancel_meta.clone()).unwrap();
    let (cancel_part, cancel_bitmap) = staging_paths(&init.final_path, 600).unwrap();
    assert!(cancel_part.exists());
    assert!(cancel_bitmap.exists());

    receiver.cancel_transfer(600);
    assert!(!cancel_part.exists());
    assert!(!cancel_bitmap.exists());
    assert!(matches!(
        receiver.begin_receive(cancel_meta),
        Err(TransferError::Cancelled)
    ));
    assert!(matches!(
        receiver.verify_completed(600, [0x11; 32]),
        Err(TransferError::Cancelled)
    ));
}

// ============================================================================
// 5. Gate B Regression Tests: OOM Guards, Crash Recovery, Symlinks, Bounds
// ============================================================================

#[test]
fn oversized_total_chunks_and_reassembler_abuse_are_rejected_without_oom() {
    let huge_chunks = MAX_TRANSFER_CHUNKS + 1;
    let huge_bytes = MAX_TRANSFER_BYTES + 1;

    assert!(compute_total_chunks(huge_bytes).is_err());
    assert!(SlidingWindowSender::new(huge_chunks, 32, Duration::from_millis(50), None).is_err());
    assert!(SlidingWindowReceiver::new(huge_chunks, None).is_err());

    let bad_meta = FileTransferMeta {
        transfer_id: 901,
        sanitized_rel_path: "bomb.bin".to_string(),
        total_bytes: huge_bytes,
        total_chunks: huge_chunks,
        file_blake3: [0xAA; 32],
    };
    assert!(TransferBitmap::new(&bad_meta).is_err());

    // Malicious raw TransferOffer wire frame advertising u32::MAX chunks is rejected before allocation.
    let mut raw_offer = Vec::new();
    raw_offer.push(0x01); // WIRE_OP_OFFER
    raw_offer.extend_from_slice(&901u64.to_le_bytes());
    raw_offer.extend_from_slice(&u64::MAX.to_le_bytes());
    raw_offer.extend_from_slice(&u32::MAX.to_le_bytes());
    raw_offer.extend_from_slice(&[0u8; 32]);
    raw_offer.extend_from_slice(&4u16.to_le_bytes());
    raw_offer.extend_from_slice(b"a.db");
    assert!(FileWireFrame::decode(&raw_offer).is_err());

    // Malicious ResumeBitmap frame exceeding MAX_BITMAP_FILE_BYTES is rejected.
    let mut raw_resume = Vec::new();
    raw_resume.push(0x02); // WIRE_OP_RESUME_BITMAP
    raw_resume.extend_from_slice(&901u64.to_le_bytes());
    raw_resume.extend_from_slice(&((MAX_BITMAP_FILE_BYTES as u32) + 1).to_le_bytes());
    assert!(FileWireFrame::decode(&raw_resume).is_err());

    // Oversized `.zbbitmap` file on disk is rejected by metadata length check before reading.
    let dir = TempDir::new().unwrap();
    let bomb_bm = dir.path().join("bomb.zbbitmap");
    let f = std::fs::File::create(&bomb_bm).unwrap();
    f.set_len((MAX_BITMAP_FILE_BYTES as u64) + 1024).unwrap();
    assert!(TransferBitmap::load(&bomb_bm).is_err());

    // ControlStreamReassembler:
    // 1) Wrap-around across u32::MAX -> 0 succeeds.
    let mut pkt = ControlStreamPacketizer::with_initial_seq(FILE_STREAM_ID_BASE, u32::MAX - 1);
    let mut reasm = ControlStreamReassembler::with_initial_seq(FILE_STREAM_ID_BASE, u32::MAX - 1);
    let payload = vec![0x7Eu8; 3000]; // spans 3 segments: u32::MAX-1, u32::MAX, 0
    let wrap_frame = FileWireFrame::ChunkData {
        meta: FileChunkMeta {
            transfer_id: 77,
            chunk_idx: 0,
            chunk_len: payload.len() as u32,
            chunk_blake3: *blake3::hash(&payload).as_bytes(),
        },
        data: payload,
    };
    let mut segs = pkt.packetize_frame(&wrap_frame, 0, 32).unwrap();
    assert!(segs.len() >= 3);
    segs.reverse();
    let mut out = Vec::new();
    for s in &segs {
        out.extend(reasm.push_segment(s).unwrap());
    }
    assert_eq!(out, vec![wrap_frame]);

    // 2) Malformed frame MUST clear assembling_buf so the very next valid frame decodes cleanly.
    let bad_hdr = ControlStreamHeader {
        conv_seq: reasm.next_expected_seq(),
        unacked_sn: 0,
        stream_id: FILE_STREAM_ID_BASE,
        wnd: 32,
        payload_len: 3,
        arq_cmd: 0x02, // ARQ_CMD_DATA_FIN
        frame_type: ControlFrameType::FileTransferChunk as u8,
    };
    let bad_seg = encode_control_segment(&bad_hdr, &[0xFF, 0x00, 0x01]).unwrap();
    assert!(reasm.push_segment(&bad_seg).is_err());

    let valid_next = FileWireFrame::SackAck {
        transfer_id: 77,
        base_chunk_idx: 1,
        sack_mask: 0,
    };
    let valid_bytes = valid_next.encode().unwrap();
    let ok_hdr = ControlStreamHeader {
        conv_seq: reasm.next_expected_seq(),
        unacked_sn: 0,
        stream_id: FILE_STREAM_ID_BASE,
        wnd: 32,
        payload_len: valid_bytes.len() as u16,
        arq_cmd: 0x02, // ARQ_CMD_DATA_FIN
        frame_type: ControlFrameType::FileTransferChunk as u8,
    };
    let ok_seg = encode_control_segment(&ok_hdr, &valid_bytes).unwrap();
    assert_eq!(reasm.push_segment(&ok_seg).unwrap(), vec![valid_next]);

    // 3) Far-future conv_seq beyond reorder window is rejected.
    let future_hdr = ControlStreamHeader {
        conv_seq: reasm.next_expected_seq().wrapping_add(100_000),
        unacked_sn: 0,
        stream_id: FILE_STREAM_ID_BASE,
        wnd: 32,
        payload_len: 1,
        arq_cmd: 0x02,
        frame_type: ControlFrameType::FileTransferChunk as u8,
    };
    let future_seg = encode_control_segment(&future_hdr, &[0x05]).unwrap();
    assert!(reasm.push_segment(&future_seg).is_err());
}

#[tokio::test]
async fn crash_recovery_with_100pct_bitmap_promotes_valid_file_and_purges_corrupt_staging() {
    let src_dir = TempDir::new().unwrap();
    let dst_dir = TempDir::new().unwrap();

    let payload = vec![0x3Cu8; TRANSFER_CHUNK_SIZE * 2 + 500];
    let src_path = src_dir.path().join("complete_on_disk.bin");
    std::fs::write(&src_path, &payload).unwrap();
    let meta = build_file_transfer_meta(701, "recover/complete_on_disk.bin", &src_path).unwrap();
    assert_eq!(meta.total_chunks, 3);

    // Case A: Simulate power loss AFTER all 3 chunks & 100% `.zbbitmap` were persisted,
    // right before atomic `rename(.zbpart, final_path)`.
    let final_path = dst_dir.path().join("recover/complete_on_disk.bin");
    std::fs::create_dir_all(final_path.parent().unwrap()).unwrap();
    let (part_path, bitmap_path) = staging_paths(&final_path, meta.transfer_id).unwrap();
    std::fs::write(&part_path, &payload).unwrap();
    let mut full_bitmap = TransferBitmap::new(&meta).unwrap();
    for i in 0..meta.total_chunks {
        full_bitmap.set(i);
    }
    assert!(full_bitmap.is_complete());
    full_bitmap.save_atomic(&bitmap_path).unwrap();

    let receiver = Arc::new(DefaultFileTransferEngine::new(
        dst_dir.path().to_path_buf(),
        None,
    ));
    let sink = Arc::new(PeerFileTransferSink::new(Arc::clone(&receiver)));
    let sender = DefaultFileTransferEngine::new(src_dir.path().to_path_buf(), Some(sink));

    // Re-running `send_file` immediately promotes `.zbpart` -> final destination with 0 chunks sent!
    sender.send_file(meta.clone(), &src_path).await.unwrap();
    assert_eq!(sender.sent_chunks_for(meta.transfer_id), 0);
    assert!(final_path.exists());
    assert!(!part_path.exists());
    assert!(!bitmap_path.exists());
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);

    // Case B: 100% `.zbbitmap` on disk, but `.zbpart` bytes were corrupted by disk bitrot.
    let meta_b = build_file_transfer_meta(702, "recover/corrupt_on_disk.bin", &src_path).unwrap();
    let final_b = dst_dir.path().join("recover/corrupt_on_disk.bin");
    let (part_b, bitmap_b) = staging_paths(&final_b, meta_b.transfer_id).unwrap();
    let mut corrupted = payload.clone();
    corrupted[10] ^= 0xFF;
    std::fs::write(&part_b, &corrupted).unwrap();
    let mut full_bm_b = TransferBitmap::new(&meta_b).unwrap();
    for i in 0..meta_b.total_chunks {
        full_bm_b.set(i);
    }
    full_bm_b.save_atomic(&bitmap_b).unwrap();

    // `begin_receive` detects corruption, discards dirty staging, and starts fresh (`0` completed).
    let init_b = receiver.begin_receive(meta_b.clone()).unwrap();
    assert!(!init_b.already_completed);
    assert!(!init_b.resumed_from_disk);
    assert_eq!(init_b.bitmap.completed_chunks(), 0);
}

#[tokio::test]
async fn long_utf8_filename_staging_paths_stay_within_255_bytes_and_transfer_succeeds() {
    let src_dir = TempDir::new().unwrap();
    let dst_dir = TempDir::new().unwrap();

    // 240-byte multi-byte UTF-8 filename (80 * 3-byte Chinese chars = 240 bytes <= 255).
    let long_name = format!("{}.bin", "零".repeat(78));
    assert!(long_name.len() > 230 && long_name.len() <= 255);

    let (part_path, bitmap_path) =
        staging_paths(&dst_dir.path().join(&long_name), 0xDEAD_BEEF_CAFE_BABE).unwrap();
    let part_name_len = part_path.file_name().unwrap().to_str().unwrap().len();
    let bm_name_len = bitmap_path.file_name().unwrap().to_str().unwrap().len();
    assert!(part_name_len <= 255, "zbpart name too long: {part_name_len}");
    assert!(
        bm_name_len + 4 <= 255,
        "zbbitmap.tmp name too long: {}",
        bm_name_len + 4
    );

    let src_path = src_dir.path().join("source.bin");
    let payload = vec![0x99u8; 8192];
    std::fs::write(&src_path, &payload).unwrap();
    let meta = build_file_transfer_meta(0xDEAD_BEEF_CAFE_BABE, &long_name, &src_path).unwrap();

    let receiver = Arc::new(DefaultFileTransferEngine::new(
        dst_dir.path().to_path_buf(),
        None,
    ));
    let sink = Arc::new(PeerFileTransferSink::new(Arc::clone(&receiver)));
    let sender = DefaultFileTransferEngine::new(src_dir.path().to_path_buf(), Some(sink));
    sender.send_file(meta, &src_path).await.unwrap();

    assert_eq!(std::fs::read(dst_dir.path().join(&long_name)).unwrap(), payload);
}

#[cfg(unix)]
#[test]
fn staging_symlink_attack_is_blocked_on_part_and_bitmap_files() {
    use std::os::unix::fs::symlink;

    let dst_dir = TempDir::new().unwrap();
    let outside_dir = TempDir::new().unwrap();
    let victim_file = outside_dir.path().join("victim.txt");
    std::fs::write(&victim_file, b"original-secret").unwrap();

    let meta = FileTransferMeta {
        transfer_id: 888,
        sanitized_rel_path: "target.bin".to_string(),
        total_bytes: 1024,
        total_chunks: 1,
        file_blake3: [0x22; 32],
    };
    let final_path = dst_dir.path().join("target.bin");
    let (part_path, bitmap_path) = staging_paths(&final_path, 888).unwrap();

    // Plant a symlink at `.zbpart` pointing outside `dst_dir`.
    symlink(&victim_file, &part_path).unwrap();
    let receiver = DefaultFileTransferEngine::new(dst_dir.path().to_path_buf(), None);
    let err = receiver.begin_receive(meta.clone()).unwrap_err();
    assert!(matches!(err, TransferError::PathTraversalBlocked(_)));
    assert_eq!(std::fs::read(&victim_file).unwrap(), b"original-secret");

    // Clean up `.zbpart` symlink and plant a symlink at `.zbbitmap` instead.
    std::fs::remove_file(&part_path).unwrap();
    symlink(&victim_file, &bitmap_path).unwrap();
    let err2 = receiver.begin_receive(meta).unwrap_err();
    assert!(matches!(err2, TransferError::PathTraversalBlocked(_)));
    assert_eq!(std::fs::read(&victim_file).unwrap(), b"original-secret");
}

#[tokio::test]
async fn clipboard_outbound_offers_are_bounded_and_recopying_old_remote_value_is_not_swallowed() {
    let engine = DefaultClipboardSyncEngine::with_config(None, Duration::from_secs(10), 4);

    // Emit 10 distinct local clipboard changes without draining -> queue stays bounded at 4.
    for i in 0..10u64 {
        let payload = format!("clipboard-item-{i}").into_bytes();
        let offer = engine
            .prepare_local_payload(ClipboardFormat::Utf8Text, payload)
            .unwrap();
        engine.on_local_clipboard_changed(offer).await.unwrap();
    }
    let drained = engine.drain_outbound_offers();
    assert_eq!(drained.len(), 4);
    assert_eq!(drained[0].clip_seq, 7);
    assert_eq!(drained[3].clip_seq, 10);

    // Remote sends H1 -> local copies H2 -> local intentionally copies H1 again -> MUST NOT be swallowed.
    let h1_bytes = b"remote-value-H1".to_vec();
    let h1_hash = *blake3::hash(&h1_bytes).as_bytes();
    let remote_offer_h1 = ClipboardOffer {
        clip_seq: 100,
        format: ClipboardFormat::Utf8Text,
        byte_len: h1_bytes.len() as u64,
        blake3_hash: h1_hash,
        inline_preview: Some(h1_bytes.clone()),
    };
    assert!(engine.handle_remote_offer(remote_offer_h1).await.unwrap());

    // Local copies distinct H2.
    let offer_h2 = engine
        .prepare_local_payload(ClipboardFormat::Utf8Text, b"local-value-H2".to_vec())
        .unwrap();
    engine.on_local_clipboard_changed(offer_h2).await.unwrap();
    assert_eq!(engine.drain_outbound_offers().len(), 1);

    // Local intentionally copies H1 again -> accepted and emitted!
    let offer_h1_again = engine
        .prepare_local_payload(ClipboardFormat::Utf8Text, h1_bytes)
        .unwrap();
    engine
        .on_local_clipboard_changed(offer_h1_again)
        .await
        .unwrap();
    assert_eq!(engine.drain_outbound_offers().len(), 1);
}

#[test]
fn compute_bulk_cap_bps_guards_against_nan_and_infinity() {
    let lan = PathProfile::Lan { fec_ratio_pct: 5 };
    let nan_cap = compute_bulk_cap_bps(lan, 100_000_000, 10_000_000, f64::NAN);
    assert_eq!(nan_cap, 4_500_000); // clamped safely to 0.05 * 90_000_000
    let inf_cap = compute_bulk_cap_bps(lan, 100_000_000, 10_000_000, f64::INFINITY);
    assert_eq!(inf_cap, 4_500_000);
}
