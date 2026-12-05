use thiserror::Error;
use zb_proto::{DeviceId, PacketSlot};

pub const REKEY_INTERVAL_SECS: u64 = 3600;
pub const REKEY_TRANSITION_WINDOW_SECS: u64 = 2;
pub const REKEY_MAX_PACKETS: u64 = 1u64 << 30;
pub const REKEY_MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const PIN_CODE_LEN: usize = 6;
pub const PIN_MAX_ATTEMPTS: u8 = 3;
pub const PIN_TTL_SECS: u64 = 120;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CipherSuite {
    Aes256Gcm = 1,
    Aes128Gcm = 2,
    ChaCha20Poly1305 = 3,
}

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("AEAD authentication failed")]
    AuthFailed,
    #[error("replay packet rejected (seq={0})")]
    ReplayRejected(u64),
    #[error("untrusted peer device")]
    UntrustedPeer,
    #[error("pairing pin attempts exhausted (retry after {cooldown_secs}s)")]
    RateLimited { cooldown_secs: u64 },
    #[error("handshake protocol error: {0}")]
    HandshakeFailed(String),
    #[error("invalid key material or buffer length")]
    InvalidKeyOrBuffer,
    #[error("key store error: {0}")]
    KeyStore(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub device_id: DeviceId,
    pub ed25519_public: [u8; 32],
    pub x25519_public: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeerRecord {
    pub device_id: DeviceId,
    pub ed25519_public: [u8; 32],
    pub x25519_public: [u8; 32],
    pub alias: String,
    pub paired_at_unix_secs: u64,
    pub unattended_allowed: bool,
}

pub trait TrustStore: Send + Sync {
    fn get_peer(&self, device_id: &DeviceId) -> Result<Option<TrustedPeerRecord>, CryptoError>;
    fn upsert_peer(&mut self, record: TrustedPeerRecord) -> Result<(), CryptoError>;
    fn remove_peer(&mut self, device_id: &DeviceId) -> Result<bool, CryptoError>;
    fn list_peers(&self) -> Result<Vec<TrustedPeerRecord>, CryptoError>;
}

pub trait Spake2PairingSession: Send {
    fn start_message(&mut self) -> Result<Vec<u8>, CryptoError>;
    fn process_peer_message(&mut self, peer_msg: &[u8]) -> Result<Vec<u8>, CryptoError>;
    fn finalize_shared_key(&self) -> Result<[u8; 32], CryptoError>;
}

pub trait NoiseHandshakeSession: Send {
    fn write_message(&mut self, payload: &[u8], out_buf: &mut [u8]) -> Result<usize, CryptoError>;
    fn read_message(&mut self, in_msg: &[u8], out_payload: &mut [u8]) -> Result<usize, CryptoError>;
    fn is_handshake_finished(&self) -> bool;
    fn session_id(&self) -> Option<u32>;
}

/// Zero-allocation in-place AEAD cipher operating directly on `PacketSlot`.
pub trait SessionAead: Send + Sync {
    fn suite(&self) -> CipherSuite;
    fn encrypt_in_place(
        &self,
        slot: &mut PacketSlot,
        aad_len: usize,
        plaintext_len: usize,
        nonce: &[u8; 12],
    ) -> Result<usize, CryptoError>;

    fn decrypt_in_place(
        &self,
        slot: &mut PacketSlot,
        aad_len: usize,
        ciphertext_with_tag_len: usize,
        nonce: &[u8; 12],
    ) -> Result<usize, CryptoError>;
}

/// Two-phase 128-bit anti-replay window (`pre_check` -> AEAD verify -> `commit`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AntiReplayWindow {
    pub highest_seq: u64,
    pub bitmap: u128,
    pub initialized: bool,
}
