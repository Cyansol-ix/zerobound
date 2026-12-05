use thiserror::Error;
use zb_proto::PathProfile;

pub const TRANSFER_CHUNK_SIZE: usize = 65_536; // 64 KB
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 32 * 1024 * 1024; // 32 MB
pub const WAN_TRANSFER_BANDWIDTH_CAP_RATIO: f32 = 0.30;
pub const WAN_MIN_TRANSFER_BPS: u64 = 64 * 1024;

#[derive(Debug, Error)]
pub enum TransferError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("path traversal attempt blocked: {0}")]
    PathTraversalBlocked(String),
    #[error("clipboard payload exceeds limit ({len} > {max})")]
    ClipboardTooLarge { len: usize, max: usize },
    #[error("chunk integrity mismatch at index {chunk_idx}")]
    HashMismatch { chunk_idx: u32 },
    #[error("transfer cancelled")]
    Cancelled,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EgressPriority {
    P0RealtimeInput = 0,
    P1RealtimeMedia = 1,
    P2ControlAndClipboardOffer = 2,
    P3BulkTransfer = 3,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardFormat {
    Utf8Text = 1,
    Html = 2,
    Rtf = 3,
    PngImage = 4,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardOffer {
    pub clip_seq: u64,
    pub format: ClipboardFormat,
    pub byte_len: u64,
    pub blake3_hash: [u8; 32],
    pub inline_preview: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTransferMeta {
    pub transfer_id: u64,
    pub sanitized_rel_path: String,
    pub total_bytes: u64,
    pub total_chunks: u32,
    pub file_blake3: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChunkMeta {
    pub transfer_id: u64,
    pub chunk_idx: u32,
    pub chunk_len: u32,
    pub chunk_blake3: [u8; 32],
}

#[async_trait::async_trait]
pub trait ClipboardSyncEngine: Send + Sync {
    async fn on_local_clipboard_changed(&self, offer: ClipboardOffer) -> Result<(), TransferError>;
    async fn handle_remote_offer(&self, offer: ClipboardOffer) -> Result<bool, TransferError>;
    async fn fetch_remote_payload(&self, clip_seq: u64) -> Result<Vec<u8>, TransferError>;
}

#[async_trait::async_trait]
pub trait FileTransferEngine: Send + Sync {
    fn update_path_profile(&self, profile: PathProfile, est_bw_bps: u64, media_bw_bps: u64);
    async fn send_file(&self, meta: FileTransferMeta, source_path: &std::path::Path) -> Result<(), TransferError>;
    async fn receive_chunk(&self, chunk: FileChunkMeta, data: &[u8]) -> Result<(), TransferError>;
}
