use std::collections::{HashMap, VecDeque};
use std::io::{Error as IoError, ErrorKind};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::{BufMut, BytesMut};
use zb_proto::{ControlFrameType, ControlStreamHeader};

use crate::contract::{
    ClipboardFormat, ClipboardOffer, ClipboardSyncEngine, MAX_CLIPBOARD_IMAGE_BYTES, TransferError,
};

/// Dedicated `0x04` reliable stream ID for clipboard offers and lazy-fetch transfers.
pub const CLIPBOARD_STREAM_ID: u16 = 0x0001;
/// Maximum inline preview size carried directly inside a `ClipboardOffer` (4 KiB).
pub const MAX_INLINE_PREVIEW_BYTES: usize = 4096;
/// Default echo suppression window protecting against OS write-back callbacks.
pub const DEFAULT_ECHO_SUPPRESSION_WINDOW: Duration = Duration::from_secs(5);
const DEFAULT_MAX_CACHED_ENTRIES: usize = 16;
const MAX_RECENT_REMOTE_HASHES: usize = 32;

const WIRE_TAG_OFFER: u8 = 0x01;
const WIRE_TAG_FETCH_REQ: u8 = 0x02;
const WIRE_TAG_FETCH_RESP: u8 = 0x03;
const WIRE_TAG_FETCH_REJECTED: u8 = 0x04;
const OFFER_FLAG_HAS_PREVIEW: u8 = 0x01;

/// Identifies whether the current clipboard content originated locally or from the remote peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOrigin {
    Local,
    Remote,
}

/// Converts a wire byte into a `ClipboardFormat`.
pub const fn clipboard_format_from_u8(raw: u8) -> Option<ClipboardFormat> {
    match raw {
        1 => Some(ClipboardFormat::Utf8Text),
        2 => Some(ClipboardFormat::Html),
        3 => Some(ClipboardFormat::Rtf),
        4 => Some(ClipboardFormat::PngImage),
        _ => None,
    }
}

/// Compact little-endian binary wire messages transmitted over `0x04` (`stream_id = 0x0001`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardWireMessage {
    Offer(ClipboardOffer),
    FetchRequest {
        clip_seq: u64,
        format: ClipboardFormat,
    },
    FetchResponse {
        clip_seq: u64,
        format: ClipboardFormat,
        blake3_hash: [u8; 32],
        payload: Vec<u8>,
    },
    FetchRejected {
        clip_seq: u64,
        reason_code: u8,
    },
}

impl ClipboardWireMessage {
    /// Serializes the clipboard wire message into a compact binary frame (no JSON).
    pub fn encode(&self) -> Result<Vec<u8>, TransferError> {
        match self {
            Self::Offer(offer) => {
                validate_clipboard_size(offer.byte_len)?;
                let preview_len = match &offer.inline_preview {
                    Some(p) => {
                        validate_clipboard_size(p.len() as u64)?;
                        p.len()
                    }
                    None => 0,
                };
                let mut buf = BytesMut::with_capacity(56 + preview_len);
                buf.put_u8(WIRE_TAG_OFFER);
                buf.put_u8(offer.format as u8);
                buf.put_u8(if offer.inline_preview.is_some() {
                    OFFER_FLAG_HAS_PREVIEW
                } else {
                    0
                });
                buf.put_u8(0);
                buf.put_u64_le(offer.clip_seq);
                buf.put_u64_le(offer.byte_len);
                buf.put_slice(&offer.blake3_hash);
                let preview_len_u32 = u32::try_from(preview_len).map_err(|_| {
                    TransferError::ClipboardTooLarge {
                        len: preview_len,
                        max: MAX_CLIPBOARD_IMAGE_BYTES,
                    }
                })?;
                buf.put_u32_le(preview_len_u32);
                if let Some(preview) = &offer.inline_preview {
                    buf.put_slice(preview);
                }
                Ok(buf.to_vec())
            }
            Self::FetchRequest { clip_seq, format } => {
                let mut buf = BytesMut::with_capacity(12);
                buf.put_u8(WIRE_TAG_FETCH_REQ);
                buf.put_u8(*format as u8);
                buf.put_u16_le(0);
                buf.put_u64_le(*clip_seq);
                Ok(buf.to_vec())
            }
            Self::FetchResponse {
                clip_seq,
                format,
                blake3_hash,
                payload,
            } => {
                validate_clipboard_size(payload.len() as u64)?;
                let payload_len_u32 = u32::try_from(payload.len()).map_err(|_| {
                    TransferError::ClipboardTooLarge {
                        len: payload.len(),
                        max: MAX_CLIPBOARD_IMAGE_BYTES,
                    }
                })?;
                let mut buf = BytesMut::with_capacity(48 + payload.len());
                buf.put_u8(WIRE_TAG_FETCH_RESP);
                buf.put_u8(*format as u8);
                buf.put_u16_le(0);
                buf.put_u64_le(*clip_seq);
                buf.put_slice(blake3_hash);
                buf.put_u32_le(payload_len_u32);
                buf.put_slice(payload);
                Ok(buf.to_vec())
            }
            Self::FetchRejected {
                clip_seq,
                reason_code,
            } => {
                let mut buf = BytesMut::with_capacity(12);
                buf.put_u8(WIRE_TAG_FETCH_REJECTED);
                buf.put_u8(*reason_code);
                buf.put_u16_le(0);
                buf.put_u64_le(*clip_seq);
                Ok(buf.to_vec())
            }
        }
    }

    /// Decodes a compact binary `0x04` clipboard wire message with full bounds & size validation.
    pub fn decode(data: &[u8]) -> Result<Self, TransferError> {
        let tag = *data.first().ok_or_else(|| {
            TransferError::Io(IoError::new(
                ErrorKind::UnexpectedEof,
                "empty clipboard wire frame",
            ))
        })?;

        match tag {
            WIRE_TAG_OFFER => {
                if data.len() < 56 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::UnexpectedEof,
                        "truncated clipboard offer header",
                    )));
                }
                let format = clipboard_format_from_u8(data[1]).ok_or_else(|| {
                    TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "unknown clipboard format",
                    ))
                })?;
                let flags = data[2];
                let clip_seq = read_u64_le(data, 4)?;
                let byte_len = read_u64_le(data, 12)?;
                validate_clipboard_size(byte_len)?;

                let mut blake3_hash = [0u8; 32];
                blake3_hash.copy_from_slice(&data[20..52]);
                let preview_len = read_u32_le(data, 52)? as usize;
                validate_clipboard_size(preview_len as u64)?;
                if data.len() != 56 + preview_len {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "clipboard offer preview length mismatch",
                    )));
                }
                let inline_preview = if (flags & OFFER_FLAG_HAS_PREVIEW) != 0 {
                    Some(data[56..56 + preview_len].to_vec())
                } else if preview_len == 0 {
                    None
                } else {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "unexpected preview bytes without preview flag",
                    )));
                };

                Ok(Self::Offer(ClipboardOffer {
                    clip_seq,
                    format,
                    byte_len,
                    blake3_hash,
                    inline_preview,
                }))
            }
            WIRE_TAG_FETCH_REQ => {
                if data.len() != 12 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "invalid clipboard fetch request length",
                    )));
                }
                let format = clipboard_format_from_u8(data[1]).ok_or_else(|| {
                    TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "unknown clipboard format",
                    ))
                })?;
                let clip_seq = read_u64_le(data, 4)?;
                Ok(Self::FetchRequest { clip_seq, format })
            }
            WIRE_TAG_FETCH_RESP => {
                if data.len() < 48 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::UnexpectedEof,
                        "truncated clipboard fetch response",
                    )));
                }
                let format = clipboard_format_from_u8(data[1]).ok_or_else(|| {
                    TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "unknown clipboard format",
                    ))
                })?;
                let clip_seq = read_u64_le(data, 4)?;
                let mut blake3_hash = [0u8; 32];
                blake3_hash.copy_from_slice(&data[12..44]);
                let payload_len = read_u32_le(data, 44)? as usize;
                validate_clipboard_size(payload_len as u64)?;
                if data.len() != 48 + payload_len {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "clipboard fetch response length mismatch",
                    )));
                }
                Ok(Self::FetchResponse {
                    clip_seq,
                    format,
                    blake3_hash,
                    payload: data[48..48 + payload_len].to_vec(),
                })
            }
            WIRE_TAG_FETCH_REJECTED => {
                if data.len() != 12 {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "invalid clipboard fetch rejected length",
                    )));
                }
                let reason_code = data[1];
                let clip_seq = read_u64_le(data, 4)?;
                Ok(Self::FetchRejected {
                    clip_seq,
                    reason_code,
                })
            }
            _ => Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "unknown clipboard wire tag",
            ))),
        }
    }

    /// Builds a `0x04` `ControlStreamHeader` descriptor for a clipboard wire payload segment.
    pub fn build_control_header(
        conv_seq: u32,
        unacked_sn: u32,
        wnd: u16,
        payload_len: u16,
        arq_cmd: u8,
    ) -> ControlStreamHeader {
        ControlStreamHeader {
            conv_seq,
            unacked_sn,
            stream_id: CLIPBOARD_STREAM_ID,
            wnd,
            payload_len,
            arq_cmd,
            frame_type: ControlFrameType::ClipboardSync as u8,
        }
    }
}

/// Async transport hook for exchanging binary-encoded `0x04` clipboard wire frames with a peer.
#[async_trait::async_trait]
pub trait ClipboardPeerTransport: Send + Sync {
    async fn send_wire_offer(&self, encoded_offer: Vec<u8>) -> Result<(), TransferError>;
    async fn fetch_wire_payload(&self, encoded_request: Vec<u8>) -> Result<Vec<u8>, TransferError>;
}

#[derive(Debug)]
struct ClipboardState {
    next_local_seq: u64,
    last_applied_origin: Option<ClipboardOrigin>,
    last_local_hash: Option<[u8; 32]>,
    last_remote_hash: Option<[u8; 32]>,
    highest_remote_seq: u64,
    recent_remote_hashes: VecDeque<([u8; 32], Instant)>,
    local_payloads: HashMap<u64, (ClipboardOffer, Vec<u8>)>,
    local_payload_order: VecDeque<u64>,
    remote_offers: HashMap<u64, ClipboardOffer>,
    remote_offer_order: VecDeque<u64>,
    remote_payload_cache: HashMap<u64, Vec<u8>>,
    remote_cache_order: VecDeque<u64>,
    outbound_offers: VecDeque<ClipboardOffer>,
    suppressed_echo_count: u64,
    remote_fetch_count: u64,
}

impl ClipboardState {
    fn new(max_cached_entries: usize) -> Self {
        Self {
            next_local_seq: 0,
            last_applied_origin: None,
            last_local_hash: None,
            last_remote_hash: None,
            highest_remote_seq: 0,
            recent_remote_hashes: VecDeque::with_capacity(MAX_RECENT_REMOTE_HASHES),
            local_payloads: HashMap::new(),
            local_payload_order: VecDeque::with_capacity(max_cached_entries),
            remote_offers: HashMap::new(),
            remote_offer_order: VecDeque::with_capacity(max_cached_entries),
            remote_payload_cache: HashMap::new(),
            remote_cache_order: VecDeque::with_capacity(max_cached_entries),
            outbound_offers: VecDeque::with_capacity(max_cached_entries),
            suppressed_echo_count: 0,
            remote_fetch_count: 0,
        }
    }

    fn push_outbound_offer(&mut self, offer: ClipboardOffer, max_entries: usize) {
        while self.outbound_offers.len() >= max_entries {
            self.outbound_offers.pop_front();
        }
        self.outbound_offers.push_back(offer);
    }

    fn prune_recent_remote_hashes(&mut self, now: Instant, window: Duration) {
        while let Some((_, recorded_at)) = self.recent_remote_hashes.front() {
            if now.duration_since(*recorded_at) > window {
                self.recent_remote_hashes.pop_front();
            } else {
                break;
            }
        }
    }

    fn record_remote_hash(&mut self, hash: [u8; 32], now: Instant) {
        if self.recent_remote_hashes.len() >= MAX_RECENT_REMOTE_HASHES {
            self.recent_remote_hashes.pop_front();
        }
        self.recent_remote_hashes.push_back((hash, now));
    }

    fn insert_local_payload(
        &mut self,
        offer: ClipboardOffer,
        payload: Vec<u8>,
        max_entries: usize,
    ) {
        let seq = offer.clip_seq;
        if !self.local_payloads.contains_key(&seq) {
            while self.local_payload_order.len() >= max_entries {
                if let Some(evicted) = self.local_payload_order.pop_front() {
                    self.local_payloads.remove(&evicted);
                }
            }
            self.local_payload_order.push_back(seq);
        }
        self.local_payloads.insert(seq, (offer, payload));
    }

    fn insert_remote_offer(&mut self, offer: ClipboardOffer, max_entries: usize) {
        let seq = offer.clip_seq;
        if !self.remote_offers.contains_key(&seq) {
            while self.remote_offer_order.len() >= max_entries {
                if let Some(evicted) = self.remote_offer_order.pop_front() {
                    self.remote_offers.remove(&evicted);
                    self.remote_payload_cache.remove(&evicted);
                }
            }
            self.remote_offer_order.push_back(seq);
        }
        self.remote_offers.insert(seq, offer);
    }

    fn insert_remote_cache(&mut self, seq: u64, payload: Vec<u8>, max_entries: usize) {
        if !self.remote_payload_cache.contains_key(&seq) {
            while self.remote_cache_order.len() >= max_entries {
                if let Some(evicted) = self.remote_cache_order.pop_front() {
                    self.remote_payload_cache.remove(&evicted);
                }
            }
            self.remote_cache_order.push_back(seq);
        }
        self.remote_payload_cache.insert(seq, payload);
    }
}

/// Bidirectional clipboard synchronization engine with Lazy Fetch and anti-loop echo suppression.
pub struct DefaultClipboardSyncEngine {
    state: Mutex<ClipboardState>,
    transport: RwLock<Option<Arc<dyn ClipboardPeerTransport>>>,
    suppression_window: Duration,
    max_cached_entries: usize,
}

impl DefaultClipboardSyncEngine {
    pub fn new(transport: Option<Arc<dyn ClipboardPeerTransport>>) -> Self {
        Self::with_config(
            transport,
            DEFAULT_ECHO_SUPPRESSION_WINDOW,
            DEFAULT_MAX_CACHED_ENTRIES,
        )
    }

    pub fn with_config(
        transport: Option<Arc<dyn ClipboardPeerTransport>>,
        suppression_window: Duration,
        max_cached_entries: usize,
    ) -> Self {
        let bounded_entries = max_cached_entries.max(1);
        Self {
            state: Mutex::new(ClipboardState::new(bounded_entries)),
            transport: RwLock::new(transport),
            suppression_window,
            max_cached_entries: bounded_entries,
        }
    }

    /// Attaches or replaces the underlying peer wire transport.
    pub fn set_transport(&self, transport: Option<Arc<dyn ClipboardPeerTransport>>) {
        match self.transport.write() {
            Ok(mut guard) => *guard = transport,
            Err(poisoned) => *poisoned.into_inner() = transport,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ClipboardState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn get_transport(&self) -> Option<Arc<dyn ClipboardPeerTransport>> {
        match self.transport.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Builds a `ClipboardOffer` from raw local bytes, enforcing the 32 MB limit and storing the
    /// payload locally so remote peers can lazily fetch it on paste.
    ///
    /// Small non-image payloads (`<= 4 KiB`) carry an inline preview; PNG images and larger
    /// payloads set `inline_preview = None` so zero bulk bytes cross the wire until pasted.
    pub fn prepare_local_payload(
        &self,
        format: ClipboardFormat,
        payload: Vec<u8>,
    ) -> Result<ClipboardOffer, TransferError> {
        validate_clipboard_size(payload.len() as u64)?;
        let blake3_hash = *blake3::hash(&payload).as_bytes();
        let inline_preview =
            if format != ClipboardFormat::PngImage && payload.len() <= MAX_INLINE_PREVIEW_BYTES {
                Some(payload.clone())
            } else {
                None
            };

        let mut st = self.lock_state();
        st.next_local_seq = st.next_local_seq.saturating_add(1);
        let offer = ClipboardOffer {
            clip_seq: st.next_local_seq,
            format,
            byte_len: payload.len() as u64,
            blake3_hash,
            inline_preview,
        };
        st.insert_local_payload(offer.clone(), payload, self.max_cached_entries);
        Ok(offer)
    }

    /// Stores a local payload associated with an externally constructed `ClipboardOffer`.
    pub fn register_local_payload(
        &self,
        offer: ClipboardOffer,
        payload: Vec<u8>,
    ) -> Result<(), TransferError> {
        validate_clipboard_size(offer.byte_len)?;
        validate_clipboard_size(payload.len() as u64)?;
        if payload.len() as u64 != offer.byte_len {
            return Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidInput,
                "local clipboard payload length does not match offer.byte_len",
            )));
        }
        let actual_hash = *blake3::hash(&payload).as_bytes();
        if actual_hash != offer.blake3_hash {
            return Err(TransferError::HashMismatch { chunk_idx: 0 });
        }
        let mut st = self.lock_state();
        st.insert_local_payload(offer, payload, self.max_cached_entries);
        Ok(())
    }

    /// Handles an incoming binary `ClipboardWireMessage::Offer` frame from the remote peer.
    pub async fn handle_wire_offer(&self, encoded_offer: &[u8]) -> Result<bool, TransferError> {
        match ClipboardWireMessage::decode(encoded_offer)? {
            ClipboardWireMessage::Offer(offer) => self.handle_remote_offer(offer).await,
            _ => Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "expected clipboard Offer wire message",
            ))),
        }
    }

    /// Answers an incoming binary `ClipboardWireMessage::FetchRequest` from the remote peer
    /// and returns a binary-encoded `FetchResponse` (or `FetchRejected` if evicted/missing).
    pub fn serve_wire_fetch_request(&self, encoded_request: &[u8]) -> Result<Vec<u8>, TransferError> {
        let (clip_seq, format) = match ClipboardWireMessage::decode(encoded_request)? {
            ClipboardWireMessage::FetchRequest { clip_seq, format } => (clip_seq, format),
            _ => {
                return Err(TransferError::Io(IoError::new(
                    ErrorKind::InvalidData,
                    "expected clipboard FetchRequest wire message",
                )));
            }
        };

        let found = {
            let st = self.lock_state();
            st.local_payloads
                .get(&clip_seq)
                .filter(|(offer, _)| offer.format == format)
                .map(|(offer, payload)| (offer.blake3_hash, payload.clone()))
        };

        match found {
            Some((blake3_hash, payload)) => {
                validate_clipboard_size(payload.len() as u64)?;
                ClipboardWireMessage::FetchResponse {
                    clip_seq,
                    format,
                    blake3_hash,
                    payload,
                }
                .encode()
            }
            None => ClipboardWireMessage::FetchRejected {
                clip_seq,
                reason_code: 1,
            }
            .encode(),
        }
    }

    /// Drains locally emitted offers queued for outbound transmission.
    pub fn drain_outbound_offers(&self) -> Vec<ClipboardOffer> {
        let mut st = self.lock_state();
        st.outbound_offers.drain(..).collect()
    }

    pub fn suppressed_echo_count(&self) -> u64 {
        self.lock_state().suppressed_echo_count
    }

    pub fn remote_fetch_count(&self) -> u64 {
        self.lock_state().remote_fetch_count
    }

    pub fn last_origin(&self) -> Option<ClipboardOrigin> {
        self.lock_state().last_applied_origin
    }

    pub fn get_remote_offer(&self, clip_seq: u64) -> Option<ClipboardOffer> {
        self.lock_state().remote_offers.get(&clip_seq).cloned()
    }
}

#[async_trait::async_trait]
impl ClipboardSyncEngine for DefaultClipboardSyncEngine {
    async fn on_local_clipboard_changed(&self, offer: ClipboardOffer) -> Result<(), TransferError> {
        validate_offer(&offer)?;

        let encoded_opt = {
            let now = Instant::now();
            let mut st = self.lock_state();
            st.prune_recent_remote_hashes(now, self.suppression_window);

            // Anti-loop insurance #1: suppress OS callback echo of recently applied remote content
            // using `origin_tag` + `blake3_hash` + recent remote-hash window. Only suppress via
            // remote hashes while the active origin is `Remote` so intentionally re-copying an
            // earlier value after copying a different local value is never falsely swallowed.
            let is_remote_origin = st.last_applied_origin == Some(ClipboardOrigin::Remote);
            let matches_active_remote =
                is_remote_origin && st.last_remote_hash == Some(offer.blake3_hash);
            let in_recent_remote_window = is_remote_origin
                && st
                    .recent_remote_hashes
                    .iter()
                    .any(|(hash, _)| *hash == offer.blake3_hash);
            let duplicate_local_event = st.last_applied_origin == Some(ClipboardOrigin::Local)
                && st.last_local_hash == Some(offer.blake3_hash);

            if matches_active_remote || in_recent_remote_window || duplicate_local_event {
                st.suppressed_echo_count = st.suppressed_echo_count.saturating_add(1);
                None
            } else {
                st.last_applied_origin = Some(ClipboardOrigin::Local);
                st.last_local_hash = Some(offer.blake3_hash);
                st.recent_remote_hashes.clear();
                st.next_local_seq = st.next_local_seq.max(offer.clip_seq);
                st.push_outbound_offer(offer.clone(), self.max_cached_entries);
                Some(ClipboardWireMessage::Offer(offer).encode()?)
            }
        };

        if let Some(encoded_offer) = encoded_opt {
            if let Some(transport) = self.get_transport() {
                transport.send_wire_offer(encoded_offer).await?;
            }
        }
        Ok(())
    }

    async fn handle_remote_offer(&self, offer: ClipboardOffer) -> Result<bool, TransferError> {
        validate_offer(&offer)?;

        let now = Instant::now();
        let mut st = self.lock_state();
        st.prune_recent_remote_hashes(now, self.suppression_window);

        // Anti-loop insurance #2: reject remote echoes of our own active local clipboard.
        if st.last_applied_origin == Some(ClipboardOrigin::Local)
            && st.last_local_hash == Some(offer.blake3_hash)
        {
            st.suppressed_echo_count = st.suppressed_echo_count.saturating_add(1);
            return Ok(false);
        }

        // Reject stale or duplicate remote sequence numbers.
        if offer.clip_seq < st.highest_remote_seq {
            st.suppressed_echo_count = st.suppressed_echo_count.saturating_add(1);
            return Ok(false);
        }
        if offer.clip_seq == st.highest_remote_seq
            && st.last_remote_hash == Some(offer.blake3_hash)
        {
            st.suppressed_echo_count = st.suppressed_echo_count.saturating_add(1);
            return Ok(false);
        }

        st.highest_remote_seq = offer.clip_seq;
        st.last_applied_origin = Some(ClipboardOrigin::Remote);
        st.last_remote_hash = Some(offer.blake3_hash);
        st.record_remote_hash(offer.blake3_hash, now);
        st.insert_remote_offer(offer, self.max_cached_entries);
        Ok(true)
    }

    async fn fetch_remote_payload(&self, clip_seq: u64) -> Result<Vec<u8>, TransferError> {
        let offer = {
            let st = self.lock_state();
            if let Some(cached) = st.remote_payload_cache.get(&clip_seq) {
                return Ok(cached.clone());
            }
            st.remote_offers.get(&clip_seq).cloned().ok_or_else(|| {
                TransferError::Io(IoError::new(
                    ErrorKind::NotFound,
                    format!("unknown remote clipboard clip_seq {clip_seq}"),
                ))
            })?
        };

        validate_offer(&offer)?;

        // Fast path: if the full payload was already included inline and passes BLAKE3 verification.
        if let Some(inline) = &offer.inline_preview {
            if inline.len() as u64 == offer.byte_len {
                let actual_hash = *blake3::hash(inline).as_bytes();
                if actual_hash != offer.blake3_hash {
                    return Err(TransferError::HashMismatch { chunk_idx: 0 });
                }
                let mut st = self.lock_state();
                st.insert_remote_cache(clip_seq, inline.clone(), self.max_cached_entries);
                return Ok(inline.clone());
            }
        }

        let transport = self.get_transport().ok_or_else(|| {
            TransferError::Io(IoError::new(
                ErrorKind::NotConnected,
                "clipboard peer transport not attached",
            ))
        })?;

        let req_bytes = ClipboardWireMessage::FetchRequest {
            clip_seq,
            format: offer.format,
        }
        .encode()?;

        let resp_bytes = transport.fetch_wire_payload(req_bytes).await?;
        match ClipboardWireMessage::decode(&resp_bytes)? {
            ClipboardWireMessage::FetchResponse {
                clip_seq: resp_seq,
                format: resp_fmt,
                blake3_hash: resp_hash,
                payload,
            } => {
                if resp_seq != clip_seq || resp_fmt != offer.format {
                    return Err(TransferError::Io(IoError::new(
                        ErrorKind::InvalidData,
                        "clipboard fetch response metadata mismatch",
                    )));
                }
                validate_clipboard_size(payload.len() as u64)?;
                if payload.len() as u64 != offer.byte_len {
                    return Err(TransferError::HashMismatch { chunk_idx: 0 });
                }
                let actual_hash = *blake3::hash(&payload).as_bytes();
                if actual_hash != offer.blake3_hash || actual_hash != resp_hash {
                    return Err(TransferError::HashMismatch { chunk_idx: 0 });
                }

                let now = Instant::now();
                let mut st = self.lock_state();
                st.remote_fetch_count = st.remote_fetch_count.saturating_add(1);
                st.last_applied_origin = Some(ClipboardOrigin::Remote);
                st.last_remote_hash = Some(actual_hash);
                st.record_remote_hash(actual_hash, now);
                st.insert_remote_cache(clip_seq, payload.clone(), self.max_cached_entries);
                Ok(payload)
            }
            ClipboardWireMessage::FetchRejected { .. } => Err(TransferError::Cancelled),
            _ => Err(TransferError::Io(IoError::new(
                ErrorKind::InvalidData,
                "unexpected wire message in response to FetchRequest",
            ))),
        }
    }
}

/// Direct peer-to-peer binary wire adapter connecting one `DefaultClipboardSyncEngine` to another.
pub struct PeerClipboardWireTransport {
    peer: Arc<DefaultClipboardSyncEngine>,
}

impl PeerClipboardWireTransport {
    pub fn new(peer: Arc<DefaultClipboardSyncEngine>) -> Self {
        Self { peer }
    }
}

#[async_trait::async_trait]
impl ClipboardPeerTransport for PeerClipboardWireTransport {
    async fn send_wire_offer(&self, encoded_offer: Vec<u8>) -> Result<(), TransferError> {
        let _ = self.peer.handle_wire_offer(&encoded_offer).await?;
        Ok(())
    }

    async fn fetch_wire_payload(&self, encoded_request: Vec<u8>) -> Result<Vec<u8>, TransferError> {
        self.peer.serve_wire_fetch_request(&encoded_request)
    }
}

fn validate_clipboard_size(byte_len: u64) -> Result<(), TransferError> {
    if byte_len > MAX_CLIPBOARD_IMAGE_BYTES as u64 {
        let len = usize::try_from(byte_len).unwrap_or(usize::MAX);
        return Err(TransferError::ClipboardTooLarge {
            len,
            max: MAX_CLIPBOARD_IMAGE_BYTES,
        });
    }
    Ok(())
}

fn validate_offer(offer: &ClipboardOffer) -> Result<(), TransferError> {
    validate_clipboard_size(offer.byte_len)?;
    if let Some(preview) = &offer.inline_preview {
        validate_clipboard_size(preview.len() as u64)?;
    }
    Ok(())
}

fn read_u32_le(data: &[u8], offset: usize) -> Result<u32, TransferError> {
    let slice = data.get(offset..offset + 4).ok_or_else(|| {
        TransferError::Io(IoError::new(
            ErrorKind::UnexpectedEof,
            "unexpected EOF reading u32",
        ))
    })?;
    let mut arr = [0u8; 4];
    arr.copy_from_slice(slice);
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(data: &[u8], offset: usize) -> Result<u64, TransferError> {
    let slice = data.get(offset..offset + 8).ok_or_else(|| {
        TransferError::Io(IoError::new(
            ErrorKind::UnexpectedEof,
            "unexpected EOF reading u64",
        ))
    })?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(slice);
    Ok(u64::from_le_bytes(arr))
}
