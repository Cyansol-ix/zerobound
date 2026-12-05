use hkdf::Hkdf;
use rand_core::{OsRng, RngCore};
use sha2::Sha256;
use snow::{Builder, HandshakeState, params::NoiseParams};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::contract::{
    CipherSuite, CryptoError, NoiseHandshakeSession, REKEY_INTERVAL_SECS, REKEY_MAX_BYTES,
    REKEY_MAX_PACKETS, REKEY_TRANSITION_WINDOW_SECS, TrustStore, TrustedPeerRecord,
};
use crate::imp::aead_inplace::ZbAeadCipher;
use crate::imp::identity::LocalDeviceKeypair;

const NOISE_PROLOGUE: &[u8] = b"ZeroBound-NoiseIK-v1";
const NOISE_PATTERN_AESGCM: &str = "Noise_IK_25519_AESGCM_BLAKE2s";
const NOISE_PATTERN_CHACHA: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

const HKDF_INFO_H2C: &[u8] = b"zb-noise-ik-k-h2c-v1";
const HKDF_INFO_C2H: &[u8] = b"zb-noise-ik-k-c2h-v1";
const REKEY_INFO_PREFIX: &[u8] = b"zb-rekey";
const MAX_KEY_EPOCH: u32 = 0x00FF_FFFF; // 24-bit epoch field in implicit 96-bit nonce

/// Directional transport keys and non-zero 32-bit `SessionID` derived upon
/// successful completion of a 1-RTT `Noise_IK` handshake.
pub struct NoiseTransportKeys {
    pub session_id: u32,
    pub suite: CipherSuite,
    pub key_h2c: Zeroizing<[u8; 32]>,
    pub key_c2h: Zeroizing<[u8; 32]>,
    pub handshake_hash: [u8; 32],
}

impl core::fmt::Debug for NoiseTransportKeys {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NoiseTransportKeys")
            .field("session_id", &self.session_id)
            .field("suite", &self.suite)
            .field("keys", &"<redacted>")
            .finish()
    }
}

impl NoiseTransportKeys {
    /// Builds Host -> Client and Client -> Host `ZbAeadCipher` instances.
    pub fn build_ciphers(&self) -> Result<(ZbAeadCipher, ZbAeadCipher), CryptoError> {
        let h2c = ZbAeadCipher::from_key32(self.suite, &self.key_h2c)?;
        let c2h = ZbAeadCipher::from_key32(self.suite, &self.key_c2h)?;
        Ok((h2c, c2h))
    }
}

fn noise_pattern_for_suite(suite: CipherSuite) -> &'static str {
    match suite {
        CipherSuite::Aes256Gcm | CipherSuite::Aes128Gcm => NOISE_PATTERN_AESGCM,
        CipherSuite::ChaCha20Poly1305 => NOISE_PATTERN_CHACHA,
    }
}

fn generate_nonzero_session_id() -> u32 {
    loop {
        let sid = OsRng.next_u32();
        if sid != 0 {
            return sid;
        }
    }
}

fn derive_transport_keys(
    suite: CipherSuite,
    session_id: u32,
    handshake_hash: &[u8],
    init_secret: &[u8; 32],
    resp_secret: &[u8; 32],
) -> Result<NoiseTransportKeys, CryptoError> {
    if handshake_hash.len() != 32 {
        return Err(CryptoError::HandshakeFailed(
            "unexpected Noise handshake hash length".to_owned(),
        ));
    }

    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(init_secret);
    ikm[32..].copy_from_slice(resp_secret);

    let hk = Hkdf::<Sha256>::new(Some(handshake_hash), ikm.as_ref());

    let mut info_h2c = [0u8; HKDF_INFO_H2C.len() + 4];
    info_h2c[..HKDF_INFO_H2C.len()].copy_from_slice(HKDF_INFO_H2C);
    info_h2c[HKDF_INFO_H2C.len()..].copy_from_slice(&session_id.to_le_bytes());

    let mut info_c2h = [0u8; HKDF_INFO_C2H.len() + 4];
    info_c2h[..HKDF_INFO_C2H.len()].copy_from_slice(HKDF_INFO_C2H);
    info_c2h[HKDF_INFO_C2H.len()..].copy_from_slice(&session_id.to_le_bytes());

    let mut key_h2c = Zeroizing::new([0u8; 32]);
    let mut key_c2h = Zeroizing::new([0u8; 32]);
    hk.expand(&info_h2c, key_h2c.as_mut())
        .map_err(|_| CryptoError::HandshakeFailed("HKDF expand K_h2c failed".to_owned()))?;
    hk.expand(&info_c2h, key_c2h.as_mut())
        .map_err(|_| CryptoError::HandshakeFailed("HKDF expand K_c2h failed".to_owned()))?;

    let mut hash_arr = [0u8; 32];
    hash_arr.copy_from_slice(handshake_hash);

    Ok(NoiseTransportKeys {
        session_id,
        suite,
        key_h2c,
        key_c2h,
        handshake_hash: hash_arr,
    })
}

enum NoisePhase {
    InitiatorWriteMsg1 {
        handshake: Box<HandshakeState>,
    },
    InitiatorReadMsg2 {
        handshake: Box<HandshakeState>,
        init_secret: Zeroizing<[u8; 32]>,
    },
    ResponderReadMsg1 {
        handshake: Box<HandshakeState>,
        trusted_peers: Vec<TrustedPeerRecord>,
    },
    ResponderWriteMsg2 {
        handshake: Box<HandshakeState>,
        init_secret: Zeroizing<[u8; 32]>,
    },
    Finished {
        keys: NoiseTransportKeys,
    },
    Failed,
}

/// 1-RTT `Noise_IK` handshake session (`Noise_IK_25519_AESGCM_BLAKE2s` or
/// `Noise_IK_25519_ChaChaPoly_BLAKE2s`) with responder-side `TrustStore` authorization.
pub struct NoiseIkSession {
    suite: CipherSuite,
    phase: NoisePhase,
    authenticated_peer: Option<TrustedPeerRecord>,
}

impl NoiseIkSession {
    /// Creates a Client (Initiator) `Noise_IK` session targeting a known Host static X25519 public key.
    pub fn new_initiator(
        local_keypair: &LocalDeviceKeypair,
        remote_host_x25519_public: &[u8; 32],
        suite: CipherSuite,
    ) -> Result<Self, CryptoError> {
        let params: NoiseParams = noise_pattern_for_suite(suite)
            .parse()
            .map_err(|e| CryptoError::HandshakeFailed(format!("invalid Noise params: {e}")))?;
        let handshake = Builder::new(params)
            .local_private_key(local_keypair.x25519_secret_bytes())
            .remote_public_key(remote_host_x25519_public)
            .prologue(NOISE_PROLOGUE)
            .build_initiator()
            .map_err(|e| CryptoError::HandshakeFailed(format!("Noise initiator build: {e}")))?;

        Ok(Self {
            suite,
            phase: NoisePhase::InitiatorWriteMsg1 {
                handshake: Box::new(handshake),
            },
            authenticated_peer: None,
        })
    }

    /// Creates a Host (Responder) `Noise_IK` session that enforces `TrustStore` membership
    /// for the initiator's static X25519 public key before completing Msg 1.
    pub fn new_responder(
        local_keypair: &LocalDeviceKeypair,
        suite: CipherSuite,
        trust_store: &dyn TrustStore,
    ) -> Result<Self, CryptoError> {
        let trusted_peers = trust_store.list_peers()?;
        let params: NoiseParams = noise_pattern_for_suite(suite)
            .parse()
            .map_err(|e| CryptoError::HandshakeFailed(format!("invalid Noise params: {e}")))?;
        let handshake = Builder::new(params)
            .local_private_key(local_keypair.x25519_secret_bytes())
            .prologue(NOISE_PROLOGUE)
            .build_responder()
            .map_err(|e| CryptoError::HandshakeFailed(format!("Noise responder build: {e}")))?;

        Ok(Self {
            suite,
            phase: NoisePhase::ResponderReadMsg1 {
                handshake: Box::new(handshake),
                trusted_peers,
            },
            authenticated_peer: None,
        })
    }

    /// Returns the authenticated `TrustedPeerRecord` on the responder side once Msg 1 succeeds.
    pub fn authenticated_peer(&self) -> Option<&TrustedPeerRecord> {
        self.authenticated_peer.as_ref()
    }

    /// Returns a reference to the derived directional transport keys once the handshake finishes.
    pub fn transport_keys(&self) -> Result<&NoiseTransportKeys, CryptoError> {
        match &self.phase {
            NoisePhase::Finished { keys } => Ok(keys),
            NoisePhase::Failed => Err(CryptoError::AuthFailed),
            _ => Err(CryptoError::HandshakeFailed(
                "Noise_IK handshake is not finished".to_owned(),
            )),
        }
    }

    /// Consumes the finished session and returns the derived directional transport keys.
    pub fn into_transport_keys(self) -> Result<NoiseTransportKeys, CryptoError> {
        match self.phase {
            NoisePhase::Finished { keys } => Ok(keys),
            NoisePhase::Failed => Err(CryptoError::AuthFailed),
            _ => Err(CryptoError::HandshakeFailed(
                "Noise_IK handshake is not finished".to_owned(),
            )),
        }
    }
}

impl NoiseHandshakeSession for NoiseIkSession {
    fn write_message(&mut self, payload: &[u8], out_buf: &mut [u8]) -> Result<usize, CryptoError> {
        let prev = core::mem::replace(&mut self.phase, NoisePhase::Failed);
        match prev {
            NoisePhase::InitiatorWriteMsg1 { mut handshake } => {
                let mut init_secret = Zeroizing::new([0u8; 32]);
                OsRng.fill_bytes(init_secret.as_mut());

                let mut inner = Zeroizing::new(Vec::with_capacity(32 + payload.len()));
                inner.extend_from_slice(init_secret.as_ref());
                inner.extend_from_slice(payload);

                let written = handshake
                    .write_message(&inner, out_buf)
                    .map_err(|e| CryptoError::HandshakeFailed(format!("Noise write Msg1: {e}")))?;

                self.phase = NoisePhase::InitiatorReadMsg2 {
                    handshake,
                    init_secret,
                };
                Ok(written)
            }

            NoisePhase::ResponderWriteMsg2 {
                mut handshake,
                init_secret,
            } => {
                let session_id = generate_nonzero_session_id();
                let mut resp_secret = Zeroizing::new([0u8; 32]);
                OsRng.fill_bytes(resp_secret.as_mut());

                let mut inner = Zeroizing::new(Vec::with_capacity(36 + payload.len()));
                inner.extend_from_slice(&session_id.to_le_bytes());
                inner.extend_from_slice(resp_secret.as_ref());
                inner.extend_from_slice(payload);

                let written = handshake
                    .write_message(&inner, out_buf)
                    .map_err(|e| CryptoError::HandshakeFailed(format!("Noise write Msg2: {e}")))?;

                let mut hash_copy = [0u8; 32];
                let h = handshake.get_handshake_hash();
                if h.len() != 32 {
                    return Err(CryptoError::HandshakeFailed(
                        "unexpected Noise handshake hash length".to_owned(),
                    ));
                }
                hash_copy.copy_from_slice(h);

                // Validate Noise protocol state machine transitions cleanly into transport mode.
                let _transport = handshake
                    .into_transport_mode()
                    .map_err(|e| CryptoError::HandshakeFailed(format!("Noise split: {e}")))?;

                let keys = derive_transport_keys(
                    self.suite,
                    session_id,
                    &hash_copy,
                    &init_secret,
                    &resp_secret,
                )?;
                self.phase = NoisePhase::Finished { keys };
                Ok(written)
            }

            _ => Err(CryptoError::HandshakeFailed(
                "write_message called in invalid Noise_IK phase".to_owned(),
            )),
        }
    }

    fn read_message(&mut self, in_msg: &[u8], out_payload: &mut [u8]) -> Result<usize, CryptoError> {
        let prev = core::mem::replace(&mut self.phase, NoisePhase::Failed);
        match prev {
            NoisePhase::ResponderReadMsg1 {
                mut handshake,
                trusted_peers,
            } => {
                let mut inner = Zeroizing::new(vec![0u8; in_msg.len()]);
                let inner_len = handshake
                    .read_message(in_msg, &mut inner)
                    .map_err(|_| CryptoError::AuthFailed)?;

                let remote_static = handshake
                    .get_remote_static()
                    .ok_or(CryptoError::UntrustedPeer)?;
                if remote_static.len() != 32 {
                    return Err(CryptoError::UntrustedPeer);
                }

                // Constant-time authorization check against TrustStore snapshot.
                let mut matched_peer = None;
                for peer in &trusted_peers {
                    if bool::from(peer.x25519_public.as_slice().ct_eq(remote_static)) {
                        matched_peer = Some(peer.clone());
                    }
                }

                let Some(peer) = matched_peer else {
                    // Silently reject unauthorized peer; inner buffer is zeroized on drop
                    // and out_payload is untouched.
                    return Err(CryptoError::UntrustedPeer);
                };

                if inner_len < 32 {
                    return Err(CryptoError::HandshakeFailed(
                        "Noise Msg1 missing key material".to_owned(),
                    ));
                }
                let user_payload = &inner[32..inner_len];
                if out_payload.len() < user_payload.len() {
                    return Err(CryptoError::InvalidKeyOrBuffer);
                }
                out_payload[..user_payload.len()].copy_from_slice(user_payload);

                let mut init_secret = Zeroizing::new([0u8; 32]);
                init_secret.copy_from_slice(&inner[..32]);

                self.authenticated_peer = Some(peer);
                self.phase = NoisePhase::ResponderWriteMsg2 {
                    handshake,
                    init_secret,
                };
                Ok(user_payload.len())
            }

            NoisePhase::InitiatorReadMsg2 {
                mut handshake,
                init_secret,
            } => {
                let mut inner = Zeroizing::new(vec![0u8; in_msg.len()]);
                let inner_len = handshake
                    .read_message(in_msg, &mut inner)
                    .map_err(|_| CryptoError::AuthFailed)?;

                if inner_len < 36 {
                    return Err(CryptoError::HandshakeFailed(
                        "Noise Msg2 missing session ID or key material".to_owned(),
                    ));
                }
                let session_id = u32::from_le_bytes([inner[0], inner[1], inner[2], inner[3]]);
                if session_id == 0 {
                    return Err(CryptoError::HandshakeFailed(
                        "responder returned invalid zero SessionID".to_owned(),
                    ));
                }

                let mut resp_secret = Zeroizing::new([0u8; 32]);
                resp_secret.copy_from_slice(&inner[4..36]);

                let user_payload = &inner[36..inner_len];
                if out_payload.len() < user_payload.len() {
                    return Err(CryptoError::InvalidKeyOrBuffer);
                }
                out_payload[..user_payload.len()].copy_from_slice(user_payload);

                let mut hash_copy = [0u8; 32];
                let h = handshake.get_handshake_hash();
                if h.len() != 32 {
                    return Err(CryptoError::HandshakeFailed(
                        "unexpected Noise handshake hash length".to_owned(),
                    ));
                }
                hash_copy.copy_from_slice(h);

                let _transport = handshake
                    .into_transport_mode()
                    .map_err(|e| CryptoError::HandshakeFailed(format!("Noise split: {e}")))?;

                let keys = derive_transport_keys(
                    self.suite,
                    session_id,
                    &hash_copy,
                    &init_secret,
                    &resp_secret,
                )?;
                self.phase = NoisePhase::Finished { keys };
                Ok(user_payload.len())
            }

            _ => Err(CryptoError::HandshakeFailed(
                "read_message called in invalid Noise_IK phase".to_owned(),
            )),
        }
    }

    fn is_handshake_finished(&self) -> bool {
        matches!(self.phase, NoisePhase::Finished { .. })
    }

    fn session_id(&self) -> Option<u32> {
        match &self.phase {
            NoisePhase::Finished { keys } => Some(keys.session_id),
            _ => None,
        }
    }
}

/// Derives the next epoch's transport key:
/// `K_next = HKDF-Expand(K_curr, "zb-rekey" || new_epoch_le)`.
pub fn derive_rekey_next(current_key: &[u8; 32], new_epoch: u32) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::from_prk(current_key).expect("32-byte key is valid SHA-256 PRK");
    let mut info = [0u8; REKEY_INFO_PREFIX.len() + 4];
    info[..REKEY_INFO_PREFIX.len()].copy_from_slice(REKEY_INFO_PREFIX);
    info[REKEY_INFO_PREFIX.len()..].copy_from_slice(&new_epoch.to_le_bytes());

    let mut next_key = Zeroizing::new([0u8; 32]);
    hk.expand(&info, next_key.as_mut())
        .expect("32-byte HKDF-Expand output is always valid");
    next_key
}

struct EpochKeySlot {
    epoch: u32,
    key_phase: bool,
    key: Zeroizing<[u8; 32]>,
    cipher: ZbAeadCipher,
}

/// Manages seamless HKDF key rotation (`K_next = HKDF-Expand(K_curr, "zb-rekey" || new_epoch)`)
/// and a 2-second dual-epoch (`old_key`, `new_key`) `KEY_PHASE` transition window so
/// in-flight out-of-order packets from the previous epoch decrypt cleanly.
pub struct RekeyManager {
    suite: CipherSuite,
    current: EpochKeySlot,
    previous: Option<EpochKeySlot>,
    transition_deadline_ms: Option<u64>,
    epoch_started_ms: u64,
    packets_in_epoch: u64,
    bytes_in_epoch: u64,
}

impl RekeyManager {
    /// Creates a new `RekeyManager` at `epoch = 0` (`KEY_PHASE = false`).
    pub fn new(
        suite: CipherSuite,
        initial_key: [u8; 32],
        now_ms: u64,
    ) -> Result<Self, CryptoError> {
        let key = Zeroizing::new(initial_key);
        let cipher = ZbAeadCipher::from_key32(suite, &key)?;
        Ok(Self {
            suite,
            current: EpochKeySlot {
                epoch: 0,
                key_phase: false,
                key,
                cipher,
            },
            previous: None,
            transition_deadline_ms: None,
            epoch_started_ms: now_ms,
            packets_in_epoch: 0,
            bytes_in_epoch: 0,
        })
    }

    #[inline]
    pub fn suite(&self) -> CipherSuite {
        self.suite
    }

    #[inline]
    pub fn current_epoch(&self) -> u32 {
        self.current.epoch
    }

    #[inline]
    pub fn current_key_phase(&self) -> bool {
        self.current.key_phase
    }

    /// Low 4 bits of the current epoch (embedded in `OuterHeader.hdr_ext` bits `0..3`).
    #[inline]
    pub fn current_epoch_low4(&self) -> u8 {
        (self.current.epoch & 0x0F) as u8
    }

    #[inline]
    pub fn current_cipher(&self) -> &ZbAeadCipher {
        &self.current.cipher
    }

    /// Records encrypted packet count and byte volume for automatic rekey threshold detection.
    #[inline]
    pub fn record_packet(&mut self, encrypted_bytes: u64) {
        self.packets_in_epoch = self.packets_in_epoch.saturating_add(1);
        self.bytes_in_epoch = self.bytes_in_epoch.saturating_add(encrypted_bytes);
    }

    /// Returns `true` when any rekey threshold is reached:
    /// - `packets_in_epoch >= 2^30`, OR
    /// - `bytes_in_epoch >= 16 GiB`, OR
    /// - elapsed epoch duration >= `3600s` (1 hour).
    #[inline]
    pub fn should_rekey(&self, now_ms: u64) -> bool {
        self.packets_in_epoch >= REKEY_MAX_PACKETS
            || self.bytes_in_epoch >= REKEY_MAX_BYTES
            || now_ms.saturating_sub(self.epoch_started_ms) >= REKEY_INTERVAL_SECS * 1000
    }

    /// Rotates to `epoch + 1`, flipping `KEY_PHASE`, deriving the next key via HKDF-Expand,
    /// and retaining the previous epoch's cipher for `REKEY_TRANSITION_WINDOW_SECS` (2s).
    pub fn rotate(&mut self, now_ms: u64) -> Result<u32, CryptoError> {
        let new_epoch = self.current.epoch.checked_add(1).ok_or_else(|| {
            CryptoError::HandshakeFailed("key epoch counter exhausted".to_owned())
        })?;
        if new_epoch > MAX_KEY_EPOCH {
            return Err(CryptoError::HandshakeFailed(
                "24-bit nonce key epoch space exhausted; full Noise_IK re-handshake required"
                    .to_owned(),
            ));
        }

        let next_key = derive_rekey_next(&self.current.key, new_epoch);
        let next_cipher = ZbAeadCipher::from_key32(self.suite, &next_key)?;
        let next_slot = EpochKeySlot {
            epoch: new_epoch,
            key_phase: !self.current.key_phase,
            key: next_key,
            cipher: next_cipher,
        };

        let old_slot = core::mem::replace(&mut self.current, next_slot);
        self.previous = Some(old_slot);
        self.transition_deadline_ms =
            Some(now_ms.saturating_add(REKEY_TRANSITION_WINDOW_SECS * 1000));
        self.epoch_started_ms = now_ms;
        self.packets_in_epoch = 0;
        self.bytes_in_epoch = 0;

        Ok(new_epoch)
    }

    /// Drops and zeroizes the previous epoch's key material once the 2-second transition
    /// window has elapsed.
    #[inline]
    pub fn expire_previous_if_needed(&mut self, now_ms: u64) {
        if let Some(deadline) = self.transition_deadline_ms {
            if now_ms >= deadline {
                self.previous = None;
                self.transition_deadline_ms = None;
            }
        }
    }

    /// Returns whether the previous epoch key is still active within the 2-second window.
    #[inline]
    pub fn has_active_previous_epoch(&self, now_ms: u64) -> bool {
        self.previous.is_some()
            && self
                .transition_deadline_ms
                .is_some_and(|deadline| now_ms < deadline)
    }

    /// Selects the matching `(epoch, &ZbAeadCipher)` for an incoming packet based on its
    /// `OuterFlags::KEY_PHASE` bit and optional 4-bit `key_epoch_low` hint, supporting
    /// both current and previous epochs during the 2-second dual-epoch transition window.
    #[inline]
    pub fn select_rx_cipher(
        &self,
        key_phase: bool,
        epoch_low4: Option<u8>,
        now_ms: u64,
    ) -> Option<(u32, &ZbAeadCipher)> {
        if self.current.key_phase == key_phase
            && epoch_low4.is_none_or(|low| (self.current.epoch & 0x0F) as u8 == (low & 0x0F))
        {
            return Some((self.current.epoch, &self.current.cipher));
        }

        if let (Some(prev), Some(deadline)) = (&self.previous, self.transition_deadline_ms) {
            if now_ms < deadline
                && prev.key_phase == key_phase
                && epoch_low4.is_none_or(|low| (prev.epoch & 0x0F) as u8 == (low & 0x0F))
            {
                return Some((prev.epoch, &prev.cipher));
            }
        }

        None
    }
}
