use aes_gcm::aead::{AeadInPlace, KeyInit, Tag};
use aes_gcm::{Aes128Gcm, Aes256Gcm};
use chacha20poly1305::ChaCha20Poly1305;
use zb_proto::{AEAD_TAG_BYTES, PacketSlot};

use crate::contract::{CipherSuite, CryptoError, SessionAead};

/// Detects at runtime whether the current CPU provides hardware AES + carryless multiply
/// acceleration (x86 AES-NI + PCLMULQDQ or AArch64 AES + PMULL).
#[inline]
pub fn has_hardware_aes() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        std::arch::is_x86_feature_detected!("aes")
            && std::arch::is_x86_feature_detected!("pclmulqdq")
    }
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("aes")
            && std::arch::is_aarch64_feature_detected!("pmull")
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

/// Selects the optimal AEAD cipher suite for the current CPU:
/// `AES-256-GCM` when hardware AES instructions are available, otherwise `ChaCha20-Poly1305`.
#[inline]
pub fn preferred_cipher_suite() -> CipherSuite {
    if has_hardware_aes() {
        CipherSuite::Aes256Gcm
    } else {
        CipherSuite::ChaCha20Poly1305
    }
}

enum CipherImpl {
    Aes256Gcm(Box<Aes256Gcm>),
    Aes128Gcm(Box<Aes128Gcm>),
    ChaCha20Poly1305(Box<ChaCha20Poly1305>),
}

/// Zero-allocation in-place AEAD cipher operating directly on 64-byte aligned `PacketSlot` buffers.
pub struct ZbAeadCipher {
    suite: CipherSuite,
    inner: CipherImpl,
}

impl core::fmt::Debug for ZbAeadCipher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ZbAeadCipher")
            .field("suite", &self.suite)
            .finish()
    }
}

impl ZbAeadCipher {
    /// Initializes a cipher for `suite` from an exact-length key slice:
    /// - `Aes256Gcm`: 32 bytes
    /// - `Aes128Gcm`: 16 bytes
    /// - `ChaCha20Poly1305`: 32 bytes
    pub fn new(suite: CipherSuite, key: &[u8]) -> Result<Self, CryptoError> {
        let inner = match suite {
            CipherSuite::Aes256Gcm => {
                let cipher = Aes256Gcm::new_from_slice(key)
                    .map_err(|_| CryptoError::InvalidKeyOrBuffer)?;
                CipherImpl::Aes256Gcm(Box::new(cipher))
            }
            CipherSuite::Aes128Gcm => {
                let cipher = Aes128Gcm::new_from_slice(key)
                    .map_err(|_| CryptoError::InvalidKeyOrBuffer)?;
                CipherImpl::Aes128Gcm(Box::new(cipher))
            }
            CipherSuite::ChaCha20Poly1305 => {
                let cipher = ChaCha20Poly1305::new_from_slice(key)
                    .map_err(|_| CryptoError::InvalidKeyOrBuffer)?;
                CipherImpl::ChaCha20Poly1305(Box::new(cipher))
            }
        };
        Ok(Self { suite, inner })
    }

    /// Initializes a cipher from a 32-byte transport key (using the first 16 bytes for `Aes128Gcm`).
    pub fn from_key32(suite: CipherSuite, key: &[u8; 32]) -> Result<Self, CryptoError> {
        match suite {
            CipherSuite::Aes128Gcm => Self::new(suite, &key[..16]),
            CipherSuite::Aes256Gcm | CipherSuite::ChaCha20Poly1305 => Self::new(suite, key),
        }
    }
}

impl SessionAead for ZbAeadCipher {
    #[inline]
    fn suite(&self) -> CipherSuite {
        self.suite
    }

    /// Encrypts plaintext in-place directly inside `slot.buf`:
    /// - AAD slice: `slot.buf[payload_offset - aad_len .. payload_offset]`
    /// - Plaintext -> Ciphertext in-place: `slot.buf[payload_offset .. payload_offset + plaintext_len]`
    /// - 16-byte Auth Tag written at: `slot.buf[payload_offset + plaintext_len .. +16]`
    ///
    /// Performs ZERO heap allocations and ZERO intermediate buffer copies.
    /// Returns `ciphertext_with_tag_len = plaintext_len + 16`.
    #[inline]
    fn encrypt_in_place(
        &self,
        slot: &mut PacketSlot,
        aad_len: usize,
        plaintext_len: usize,
        nonce: &[u8; 12],
    ) -> Result<usize, CryptoError> {
        let payload_offset = slot.payload_offset as usize;
        if payload_offset < aad_len {
            return Err(CryptoError::InvalidKeyOrBuffer);
        }
        let ct_with_tag_len = plaintext_len
            .checked_add(AEAD_TAG_BYTES)
            .ok_or(CryptoError::InvalidKeyOrBuffer)?;
        let end = payload_offset
            .checked_add(ct_with_tag_len)
            .ok_or(CryptoError::InvalidKeyOrBuffer)?;
        if end > slot.buf.len() {
            return Err(CryptoError::InvalidKeyOrBuffer);
        }

        let aad_start = payload_offset - aad_len;
        let (head, tail) = slot.buf.split_at_mut(payload_offset);
        let aad = &head[aad_start..payload_offset];
        let (data, tag_tail) = tail.split_at_mut(plaintext_len);
        let tag_out = &mut tag_tail[..AEAD_TAG_BYTES];

        match &self.inner {
            CipherImpl::Aes256Gcm(c) => {
                let tag = c
                    .encrypt_in_place_detached(nonce.into(), aad, data)
                    .map_err(|_| CryptoError::AuthFailed)?;
                tag_out.copy_from_slice(tag.as_slice());
            }
            CipherImpl::Aes128Gcm(c) => {
                let tag = c
                    .encrypt_in_place_detached(nonce.into(), aad, data)
                    .map_err(|_| CryptoError::AuthFailed)?;
                tag_out.copy_from_slice(tag.as_slice());
            }
            CipherImpl::ChaCha20Poly1305(c) => {
                let tag = c
                    .encrypt_in_place_detached(nonce.into(), aad, data)
                    .map_err(|_| CryptoError::AuthFailed)?;
                tag_out.copy_from_slice(tag.as_slice());
            }
        }

        slot.payload_len = ct_with_tag_len as u16;
        slot.total_wire_len = (aad_len + ct_with_tag_len) as u32;
        Ok(ct_with_tag_len)
    }

    /// Verifies AEAD tag and decrypts ciphertext in-place directly inside `slot.buf`:
    /// - AAD slice: `slot.buf[payload_offset - aad_len .. payload_offset]`
    /// - Ciphertext -> Plaintext in-place: `slot.buf[payload_offset .. payload_offset + plaintext_len]`
    /// - 16-byte Auth Tag read from: `slot.buf[payload_offset + plaintext_len .. +16]`
    ///
    /// Performs ZERO heap allocations and ZERO intermediate buffer copies.
    /// Returns `plaintext_len = ciphertext_with_tag_len - 16`.
    #[inline]
    fn decrypt_in_place(
        &self,
        slot: &mut PacketSlot,
        aad_len: usize,
        ciphertext_with_tag_len: usize,
        nonce: &[u8; 12],
    ) -> Result<usize, CryptoError> {
        let payload_offset = slot.payload_offset as usize;
        if payload_offset < aad_len || ciphertext_with_tag_len < AEAD_TAG_BYTES {
            return Err(CryptoError::InvalidKeyOrBuffer);
        }
        let end = payload_offset
            .checked_add(ciphertext_with_tag_len)
            .ok_or(CryptoError::InvalidKeyOrBuffer)?;
        if end > slot.buf.len() {
            return Err(CryptoError::InvalidKeyOrBuffer);
        }

        let plaintext_len = ciphertext_with_tag_len - AEAD_TAG_BYTES;
        let aad_start = payload_offset - aad_len;
        let (head, tail) = slot.buf.split_at_mut(payload_offset);
        let aad = &head[aad_start..payload_offset];
        let (data, tag_tail) = tail.split_at_mut(plaintext_len);
        let tag_bytes: [u8; AEAD_TAG_BYTES] = tag_tail[..AEAD_TAG_BYTES]
            .try_into()
            .map_err(|_| CryptoError::InvalidKeyOrBuffer)?;

        match &self.inner {
            CipherImpl::Aes256Gcm(c) => {
                let tag = Tag::<Aes256Gcm>::from(tag_bytes);
                c.decrypt_in_place_detached(nonce.into(), aad, data, &tag)
                    .map_err(|_| CryptoError::AuthFailed)?;
            }
            CipherImpl::Aes128Gcm(c) => {
                let tag = Tag::<Aes128Gcm>::from(tag_bytes);
                c.decrypt_in_place_detached(nonce.into(), aad, data, &tag)
                    .map_err(|_| CryptoError::AuthFailed)?;
            }
            CipherImpl::ChaCha20Poly1305(c) => {
                let tag = chacha20poly1305::Tag::from(tag_bytes);
                c.decrypt_in_place_detached(nonce.into(), aad, data, &tag)
                    .map_err(|_| CryptoError::AuthFailed)?;
            }
        }

        slot.payload_len = plaintext_len as u16;
        slot.total_wire_len = (aad_len + plaintext_len) as u32;
        Ok(plaintext_len)
    }
}

/// Helper to place AAD immediately preceding `slot.payload_offset` and plaintext at `slot.payload_offset`.
#[inline]
pub fn prepare_slot_for_encrypt(
    slot: &mut PacketSlot,
    aad: &[u8],
    plaintext: &[u8],
) -> Result<(), CryptoError> {
    let payload_offset = slot.payload_offset as usize;
    if payload_offset < aad.len() {
        return Err(CryptoError::InvalidKeyOrBuffer);
    }
    let end = payload_offset
        .checked_add(plaintext.len())
        .and_then(|v| v.checked_add(AEAD_TAG_BYTES))
        .ok_or(CryptoError::InvalidKeyOrBuffer)?;
    if end > slot.buf.len() {
        return Err(CryptoError::InvalidKeyOrBuffer);
    }
    let aad_start = payload_offset - aad.len();
    slot.buf[aad_start..payload_offset].copy_from_slice(aad);
    slot.buf[payload_offset..payload_offset + plaintext.len()].copy_from_slice(plaintext);
    slot.payload_len = plaintext.len() as u16;
    slot.total_wire_len = (aad.len() + plaintext.len()) as u32;
    Ok(())
}

/// Returns the contiguous wire slice (`[AAD || Ciphertext || Tag]`) inside `slot.buf` after encryption.
#[inline]
pub fn slot_wire_bytes(slot: &PacketSlot, aad_len: usize) -> Result<&[u8], CryptoError> {
    let payload_offset = slot.payload_offset as usize;
    let total = slot.total_wire_len as usize;
    if payload_offset < aad_len || total < aad_len {
        return Err(CryptoError::InvalidKeyOrBuffer);
    }
    let start = payload_offset - aad_len;
    let end = start
        .checked_add(total)
        .ok_or(CryptoError::InvalidKeyOrBuffer)?;
    if end > slot.buf.len() {
        return Err(CryptoError::InvalidKeyOrBuffer);
    }
    Ok(&slot.buf[start..end])
}
