//! `zb-transfer` implementation: path traversal guard, bidirectional lazy-fetch clipboard sync,
//! `0x04` BLAKE3 resumable chunked file transfer engine, and strict-priority egress scheduler.

pub mod clipboard;
pub mod egress_scheduler;
pub mod file_transfer;
pub mod path_guard;

pub use clipboard::{
    CLIPBOARD_STREAM_ID, ClipboardOrigin, ClipboardPeerTransport, ClipboardWireMessage,
    DEFAULT_ECHO_SUPPRESSION_WINDOW, DefaultClipboardSyncEngine, MAX_INLINE_PREVIEW_BYTES,
    PeerClipboardWireTransport, clipboard_format_from_u8,
};
pub use egress_scheduler::{
    BandwidthBudget, BulkTokenBucket, EgressScheduler, LAN_MAX_BURST_BYTES, LAN_MIN_TRANSFER_BPS,
    ScheduledPacket, SharedBulkRateController, WAN_CONTENTION_PAUSE_US, WAN_MAX_BURST_BYTES,
    compute_bulk_cap_bps,
};
pub use file_transfer::{
    CONTROL_STREAM_HEADER_BYTES, ControlStreamPacketizer, ControlStreamReassembler,
    DEFAULT_ARQ_RTO, DEFAULT_SLIDING_WINDOW_CHUNKS, DefaultFileTransferEngine, FILE_STREAM_ID_BASE,
    FileChunkSink, FileWireFrame, MAX_ARQ_RTO, MAX_BITMAP_FILE_BYTES, MAX_CONTROL_SEGMENT_PAYLOAD,
    MAX_PENDING_SEGMENTS, MAX_REASSEMBLER_BUFFER_BYTES, MAX_SLIDING_WINDOW_CHUNKS,
    MAX_TRANSFER_BYTES, MAX_TRANSFER_CHUNKS, PeerFileTransferSink, ReceiveSessionInit,
    SlidingWindowReceiver, SlidingWindowSender, TransferBitmap, build_file_transfer_meta,
    compute_file_blake3, compute_total_chunks, decode_control_segment, encode_control_segment,
    expected_chunk_len, staging_paths,
};
pub use path_guard::{is_windows_reserved_name, resolve_safe_destination, sanitize_relative_path};
