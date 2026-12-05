use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use bytes::{Buf, BufMut, BytesMut};
use subtle::ConstantTimeEq;
use zb_proto::DeviceId;

use crate::contract::{CryptoError, TrustStore, TrustedPeerRecord};

const TRUST_FILE_MAGIC: &[u8; 4] = b"ZBTS";
const TRUST_FILE_VERSION: u16 = 1;
const TRUST_HEADER_LEN: usize = 12; // 4B magic + 2B version + 2B reserved + 4B count
const TRUST_TRAILER_LEN: usize = 32; // BLAKE3 integrity digest

/// Constant-time lookup helper to check whether a peer's X25519 static public key
/// is registered in any `TrustStore`.
pub fn find_trusted_peer_by_x25519(
    store: &dyn TrustStore,
    x25519_public: &[u8; 32],
) -> Result<Option<TrustedPeerRecord>, CryptoError> {
    let peers = store.list_peers()?;
    let mut matched = None;
    for peer in peers {
        if bool::from(peer.x25519_public.ct_eq(x25519_public)) {
            matched = Some(peer);
        }
    }
    Ok(matched)
}

/// In-memory TOFU trust store backed by a deterministic `BTreeMap`.
#[derive(Debug, Default, Clone)]
pub struct InMemoryTrustStore {
    peers: BTreeMap<[u8; 16], TrustedPeerRecord>,
}

impl InMemoryTrustStore {
    pub fn new() -> Self {
        Self {
            peers: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    pub fn get_peer_by_x25519(&self, x25519_public: &[u8; 32]) -> Option<TrustedPeerRecord> {
        let mut matched = None;
        for peer in self.peers.values() {
            if bool::from(peer.x25519_public.ct_eq(x25519_public)) {
                matched = Some(peer.clone());
            }
        }
        matched
    }
}

impl TrustStore for InMemoryTrustStore {
    fn get_peer(&self, device_id: &DeviceId) -> Result<Option<TrustedPeerRecord>, CryptoError> {
        Ok(self.peers.get(&device_id.0).cloned())
    }

    fn upsert_peer(&mut self, record: TrustedPeerRecord) -> Result<(), CryptoError> {
        self.peers.insert(record.device_id.0, record);
        Ok(())
    }

    fn remove_peer(&mut self, device_id: &DeviceId) -> Result<bool, CryptoError> {
        Ok(self.peers.remove(&device_id.0).is_some())
    }

    fn list_peers(&self) -> Result<Vec<TrustedPeerRecord>, CryptoError> {
        Ok(self.peers.values().cloned().collect())
    }
}

/// Persistent binary TOFU trust store with atomic replace and BLAKE3 integrity protection.
#[derive(Debug)]
pub struct FileTrustStore {
    path: PathBuf,
    inner: InMemoryTrustStore,
}

impl FileTrustStore {
    /// Opens an existing trust store file or creates an empty in-memory store bound to `path`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, CryptoError> {
        let path = path.into();
        let inner = if path.exists() {
            let bytes = fs::read(&path)
                .map_err(|e| CryptoError::KeyStore(format!("failed to read trust store: {e}")))?;
            decode_trust_store(&bytes)?
        } else {
            InMemoryTrustStore::new()
        };
        Ok(Self { path, inner })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get_peer_by_x25519(&self, x25519_public: &[u8; 32]) -> Option<TrustedPeerRecord> {
        self.inner.get_peer_by_x25519(x25519_public)
    }

    fn persist(&self) -> Result<(), CryptoError> {
        let encoded = encode_trust_store(&self.inner)?;
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    CryptoError::KeyStore(format!("failed to create trust store directory: {e}"))
                })?;
            }
        }

        let tmp_path = temp_path_for(&self.path);
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts.open(&tmp_path).map_err(|e| {
            CryptoError::KeyStore(format!("failed to open temp trust store file: {e}"))
        })?;
        file.write_all(&encoded).map_err(|e| {
            CryptoError::KeyStore(format!("failed to write temp trust store file: {e}"))
        })?;
        file.sync_all().map_err(|e| {
            CryptoError::KeyStore(format!("failed to sync temp trust store file: {e}"))
        })?;
        drop(file);

        fs::rename(&tmp_path, &self.path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            CryptoError::KeyStore(format!("failed to atomically replace trust store: {e}"))
        })?;
        Ok(())
    }
}

impl TrustStore for FileTrustStore {
    fn get_peer(&self, device_id: &DeviceId) -> Result<Option<TrustedPeerRecord>, CryptoError> {
        self.inner.get_peer(device_id)
    }

    fn upsert_peer(&mut self, record: TrustedPeerRecord) -> Result<(), CryptoError> {
        if record.alias.len() > u16::MAX as usize {
            return Err(CryptoError::KeyStore(
                "peer alias exceeds maximum length (65535 bytes)".to_owned(),
            ));
        }
        let previous = self.inner.peers.insert(record.device_id.0, record.clone());
        if let Err(err) = self.persist() {
            match previous {
                Some(old) => {
                    self.inner.peers.insert(old.device_id.0, old);
                }
                None => {
                    self.inner.peers.remove(&record.device_id.0);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    fn remove_peer(&mut self, device_id: &DeviceId) -> Result<bool, CryptoError> {
        let Some(removed) = self.inner.peers.remove(&device_id.0) else {
            return Ok(false);
        };
        if let Err(err) = self.persist() {
            self.inner.peers.insert(removed.device_id.0, removed);
            return Err(err);
        }
        Ok(true)
    }

    fn list_peers(&self) -> Result<Vec<TrustedPeerRecord>, CryptoError> {
        self.inner.list_peers()
    }
}

fn temp_path_for(target: &Path) -> PathBuf {
    let mut name = target
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "trust_store".into());
    name.push(".tmp");
    target.with_file_name(name)
}

fn encode_trust_store(store: &InMemoryTrustStore) -> Result<BytesMut, CryptoError> {
    let count = u32::try_from(store.peers.len())
        .map_err(|_| CryptoError::KeyStore("too many peers in trust store".to_owned()))?;
    let mut out =
        BytesMut::with_capacity(TRUST_HEADER_LEN + store.peers.len() * 128 + TRUST_TRAILER_LEN);
    out.put_slice(TRUST_FILE_MAGIC);
    out.put_u16_le(TRUST_FILE_VERSION);
    out.put_u16_le(0);
    out.put_u32_le(count);

    for peer in store.peers.values() {
        let alias_bytes = peer.alias.as_bytes();
        let alias_len = u16::try_from(alias_bytes.len())
            .map_err(|_| CryptoError::KeyStore("peer alias exceeds 65535 bytes".to_owned()))?;
        out.put_slice(&peer.device_id.0);
        out.put_slice(&peer.ed25519_public);
        out.put_slice(&peer.x25519_public);
        out.put_u64_le(peer.paired_at_unix_secs);
        out.put_u8(u8::from(peer.unattended_allowed));
        out.put_u16_le(alias_len);
        out.put_slice(alias_bytes);
    }

    let digest = blake3::hash(&out);
    out.put_slice(digest.as_bytes());
    Ok(out)
}

fn decode_trust_store(bytes: &[u8]) -> Result<InMemoryTrustStore, CryptoError> {
    if bytes.len() < TRUST_HEADER_LEN + TRUST_TRAILER_LEN {
        return Err(CryptoError::KeyStore(
            "trust store file truncated".to_owned(),
        ));
    }
    let body_len = bytes.len() - TRUST_TRAILER_LEN;
    let (mut body, trailer) = bytes.split_at(body_len);
    let expected_digest = blake3::hash(body);
    if !bool::from(expected_digest.as_bytes().ct_eq(trailer)) {
        return Err(CryptoError::KeyStore(
            "trust store integrity check failed".to_owned(),
        ));
    }

    let mut magic = [0u8; 4];
    body.copy_to_slice(&mut magic);
    if &magic != TRUST_FILE_MAGIC {
        return Err(CryptoError::KeyStore(
            "invalid trust store magic".to_owned(),
        ));
    }
    let version = body.get_u16_le();
    if version != TRUST_FILE_VERSION {
        return Err(CryptoError::KeyStore(format!(
            "unsupported trust store version: {version}"
        )));
    }
    let _reserved = body.get_u16_le();
    let count = body.get_u32_le() as usize;

    let mut store = InMemoryTrustStore::new();
    for _ in 0..count {
        const FIXED_REC_LEN: usize = 16 + 32 + 32 + 8 + 1 + 2;
        if body.remaining() < FIXED_REC_LEN {
            return Err(CryptoError::KeyStore(
                "truncated record in trust store".to_owned(),
            ));
        }

        let mut device_id = [0u8; 16];
        body.copy_to_slice(&mut device_id);

        let mut ed25519_public = [0u8; 32];
        body.copy_to_slice(&mut ed25519_public);

        let mut x25519_public = [0u8; 32];
        body.copy_to_slice(&mut x25519_public);

        let paired_at_unix_secs = body.get_u64_le();

        let unattended_allowed = match body.get_u8() {
            0 => false,
            1 => true,
            other => {
                return Err(CryptoError::KeyStore(format!(
                    "invalid unattended flag byte: {other}"
                )));
            }
        };

        let alias_len = body.get_u16_le() as usize;
        if body.remaining() < alias_len {
            return Err(CryptoError::KeyStore(
                "truncated alias in trust store".to_owned(),
            ));
        }
        let alias = std::str::from_utf8(&body[..alias_len])
            .map_err(|_| CryptoError::KeyStore("invalid UTF-8 peer alias".to_owned()))?
            .to_owned();
        body.advance(alias_len);

        store.upsert_peer(TrustedPeerRecord {
            device_id: DeviceId(device_id),
            ed25519_public,
            x25519_public,
            alias,
            paired_at_unix_secs,
            unattended_allowed,
        })?;
    }

    if body.has_remaining() {
        return Err(CryptoError::KeyStore(
            "unexpected trailing bytes in trust store".to_owned(),
        ));
    }

    Ok(store)
}
