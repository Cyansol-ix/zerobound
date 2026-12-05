//! `zb-crypto` implementation modules:
//! - `identity`: Ed25519 + X25519 long-term device keypair & `DeviceId` derivation
//! - `trust`: In-memory & persistent binary TOFU `TrustStore`
//! - `spake2_pair`: SPAKE2 (Ed25519Group) 6-digit PIN pairing & rate limiter
//! - `noise_ik`: 1-RTT `Noise_IK` handshake & dual-epoch HKDF `RekeyManager`
//! - `aead_inplace`: Zero-allocation in-place AEAD on `PacketSlot`
//! - `replay`: Two-phase 128-bit `AntiReplayTracker` & 32->64-bit seq expansion
//! - `punch_mac`: `0xF1` P2P `PunchProbePacket` HMAC-BLAKE2s-128 signing & verification

pub mod aead_inplace;
pub mod identity;
pub mod noise_ik;
pub mod punch_mac;
pub mod replay;
pub mod spake2_pair;
pub mod trust;

pub use aead_inplace::{
    ZbAeadCipher, has_hardware_aes, preferred_cipher_suite, prepare_slot_for_encrypt,
    slot_wire_bytes,
};
pub use identity::LocalDeviceKeypair;
pub use noise_ik::{NoiseIkSession, NoiseTransportKeys, RekeyManager, derive_rekey_next};
pub use punch_mac::{sign_punch_probe, verify_punch_probe};
pub use replay::{AntiReplayTracker, expand_seq_64};
pub use spake2_pair::{
    PIN_MAX_COOLDOWN_SECS, PinAttemptLimiter, PinFailureOutcome, Spake2Pairer, Spake2Role,
    generate_pairing_pin, validate_pairing_pin,
};
pub use trust::{FileTrustStore, InMemoryTrustStore, find_trusted_peer_by_x25519};
