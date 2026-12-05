use core::fmt;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};
use zb_proto::DeviceId;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::contract::{CryptoError, DeviceIdentity};

const X25519_DERIVE_CONTEXT: &str = "zerobound.x25519.static.v1";
const X25519_BINDING_DOMAIN: &[u8] = b"zerobound-x25519-binding-v1";

/// Long-term local device keypair binding an Ed25519 signing identity
/// with an X25519 static Diffie-Hellman keypair (zeroized on drop).
#[derive(ZeroizeOnDrop)]
pub struct LocalDeviceKeypair {
    ed25519_signing: SigningKey,
    x25519_secret_bytes: Zeroizing<[u8; 32]>,
    #[zeroize(skip)]
    x25519_public_bytes: [u8; 32],
    #[zeroize(skip)]
    device_id: DeviceId,
}

impl fmt::Debug for LocalDeviceKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalDeviceKeypair")
            .field("device_id", &self.device_id)
            .field("ed25519_public", &self.ed25519_public_bytes())
            .field("x25519_public", &self.x25519_public_bytes)
            .field("secrets", &"<redacted>")
            .finish()
    }
}

impl LocalDeviceKeypair {
    /// Generates a fresh cryptographic Ed25519 + X25519 keypair from OS CSPRNG.
    pub fn generate() -> Self {
        let mut ed_seed = Zeroizing::new([0u8; 32]);
        let mut x_seed = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(ed_seed.as_mut());
        OsRng.fill_bytes(x_seed.as_mut());
        Self::from_secret_bytes(*ed_seed, *x_seed)
    }

    /// Reconstructs a keypair from explicit 32-byte Ed25519 and X25519 private seeds.
    pub fn from_secret_bytes(mut ed25519_secret: [u8; 32], mut x25519_secret: [u8; 32]) -> Self {
        let ed25519_signing = SigningKey::from_bytes(&ed25519_secret);
        ed25519_secret.zeroize();

        let x_static = X25519StaticSecret::from(x25519_secret);
        x25519_secret.zeroize();
        let x25519_public_bytes = X25519PublicKey::from(&x_static).to_bytes();
        let x25519_secret_bytes = Zeroizing::new(x_static.to_bytes());
        let ed_pub = ed25519_signing.verifying_key().to_bytes();
        let device_id = Self::derive_device_id(&ed_pub);

        Self {
            ed25519_signing,
            x25519_secret_bytes,
            x25519_public_bytes,
            device_id,
        }
    }

    /// Deterministically derives both the Ed25519 identity and bound X25519 static key
    /// from a single 32-byte master seed (suitable for OS Keychain / DPAPI / AndroidKeyStore).
    pub fn from_ed25519_seed(seed: [u8; 32]) -> Self {
        let derived_x = Zeroizing::new(blake3::derive_key(X25519_DERIVE_CONTEXT, &seed));
        Self::from_secret_bytes(seed, *derived_x)
    }

    /// Derives the 16-byte `DeviceId` from `BLAKE3(ed25519_public)[0..16]`.
    pub fn derive_device_id(ed25519_public: &[u8; 32]) -> DeviceId {
        let hash = blake3::hash(ed25519_public);
        let mut id = [0u8; 16];
        id.copy_from_slice(&hash.as_bytes()[..16]);
        DeviceId(id)
    }

    /// Computes the 16-byte SHA-256 public key fingerprint (`SHA-256(ed25519_public)[0..16]`).
    pub fn pubkey_fingerprint(ed25519_public: &[u8; 32]) -> [u8; 16] {
        let digest = Sha256::digest(ed25519_public);
        let mut fp = [0u8; 16];
        fp.copy_from_slice(&digest[..16]);
        fp
    }

    /// Returns this device's derived `DeviceId`.
    #[inline]
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    /// Returns the 32-byte Ed25519 verifying public key.
    #[inline]
    pub fn ed25519_public_bytes(&self) -> [u8; 32] {
        self.ed25519_signing.verifying_key().to_bytes()
    }

    /// Returns the 32-byte X25519 static public key.
    #[inline]
    pub fn x25519_public_bytes(&self) -> [u8; 32] {
        self.x25519_public_bytes
    }

    /// Returns the raw 32-byte X25519 static private key for Noise_IK initialization.
    #[inline]
    pub fn x25519_secret_bytes(&self) -> &[u8; 32] {
        &self.x25519_secret_bytes
    }

    /// Exports the 32-byte Ed25519 secret seed wrapped in `Zeroizing`.
    pub fn ed25519_secret_bytes(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.ed25519_signing.to_bytes())
    }

    /// Returns the public `DeviceIdentity` record.
    pub fn identity(&self) -> DeviceIdentity {
        DeviceIdentity {
            device_id: self.device_id,
            ed25519_public: self.ed25519_public_bytes(),
            x25519_public: self.x25519_public_bytes,
        }
    }

    /// Signs `message` with the device's Ed25519 long-term signing key.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.ed25519_signing.sign(message).to_bytes()
    }

    /// Strictly verifies an Ed25519 signature (rejecting small-order/malleable encodings).
    pub fn verify(
        ed25519_public: &[u8; 32],
        message: &[u8],
        signature: &[u8; 64],
    ) -> Result<(), CryptoError> {
        let verifying_key = VerifyingKey::from_bytes(ed25519_public)
            .map_err(|_| CryptoError::InvalidKeyOrBuffer)?;
        let sig = Signature::from_bytes(signature);
        verifying_key
            .verify_strict(message, &sig)
            .map_err(|_| CryptoError::AuthFailed)
    }

    /// Verifies a signature against this device's own Ed25519 public key.
    pub fn verify_self(&self, message: &[u8], signature: &[u8; 64]) -> Result<(), CryptoError> {
        Self::verify(&self.ed25519_public_bytes(), message, signature)
    }

    /// Produces an Ed25519 signature cryptographically binding `ed25519_public` and `x25519_public`.
    pub fn sign_x25519_binding(&self) -> [u8; 64] {
        let mut msg = [0u8; X25519_BINDING_DOMAIN.len() + 64];
        msg[..X25519_BINDING_DOMAIN.len()].copy_from_slice(X25519_BINDING_DOMAIN);
        msg[X25519_BINDING_DOMAIN.len()..X25519_BINDING_DOMAIN.len() + 32]
            .copy_from_slice(&self.ed25519_public_bytes());
        msg[X25519_BINDING_DOMAIN.len() + 32..].copy_from_slice(&self.x25519_public_bytes);
        self.sign(&msg)
    }

    /// Verifies that `identity.x25519_public` is bound to `identity.ed25519_public`
    /// and that `identity.device_id` matches `BLAKE3(ed25519_public)[0..16]`.
    pub fn verify_x25519_binding(
        identity: &DeviceIdentity,
        signature: &[u8; 64],
    ) -> Result<(), CryptoError> {
        if Self::derive_device_id(&identity.ed25519_public) != identity.device_id {
            return Err(CryptoError::AuthFailed);
        }
        let mut msg = [0u8; X25519_BINDING_DOMAIN.len() + 64];
        msg[..X25519_BINDING_DOMAIN.len()].copy_from_slice(X25519_BINDING_DOMAIN);
        msg[X25519_BINDING_DOMAIN.len()..X25519_BINDING_DOMAIN.len() + 32]
            .copy_from_slice(&identity.ed25519_public);
        msg[X25519_BINDING_DOMAIN.len() + 32..].copy_from_slice(&identity.x25519_public);
        Self::verify(&identity.ed25519_public, &msg, signature)
    }

    /// Computes a static X25519 Diffie-Hellman shared secret with a peer's X25519 public key.
    pub fn diffie_hellman(&self, peer_x25519_public: &[u8; 32]) -> Zeroizing<[u8; 32]> {
        let secret = X25519StaticSecret::from(*self.x25519_secret_bytes);
        let peer_pub = X25519PublicKey::from(*peer_x25519_public);
        Zeroizing::new(secret.diffie_hellman(&peer_pub).to_bytes())
    }
}
