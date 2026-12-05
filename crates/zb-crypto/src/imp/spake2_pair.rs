use std::collections::HashMap;

use blake2::{Blake2s256, Digest};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::Rng;
use rand_core::OsRng;
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::contract::{
    CryptoError, PIN_CODE_LEN, PIN_MAX_ATTEMPTS, PIN_TTL_SECS, Spake2PairingSession,
};

type HmacSha256 = Hmac<Sha256>;

pub const PIN_MAX_COOLDOWN_SECS: u64 = 900;

const MSG_TAG_PAKE: u8 = 0x01;
const MSG_TAG_CONFIRM: u8 = 0x02;
const MSG_TAG_PAKE_AND_CONFIRM: u8 = 0x03;
const CONFIRM_MAC_LEN: usize = 32;

const TRANSCRIPT_DOMAIN: &[u8] = b"zb-spake2-transcript-v1";
const HKDF_INFO_SHARED_KEY: &[u8] = b"zb-spake2-shared-key-v1";
const HKDF_INFO_CONFIRM_KEY: &[u8] = b"zb-spake2-confirm-mac-v1";
const CONFIRM_LABEL_C2H: &[u8] = b"C2H";
const CONFIRM_LABEL_H2C: &[u8] = b"H2C";

/// Validates that a pairing PIN consists of exactly 6 ASCII digits (`000000..=999999`).
pub fn validate_pairing_pin(pin: &str) -> Result<(), CryptoError> {
    if pin.len() != PIN_CODE_LEN || !pin.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CryptoError::HandshakeFailed(format!(
            "pairing PIN must be exactly {PIN_CODE_LEN} ASCII digits"
        )));
    }
    Ok(())
}

/// Generates a CSPRNG 6-digit numeric pairing PIN (`000000..=999999`).
pub fn generate_pairing_pin() -> String {
    let code: u32 = OsRng.gen_range(0..1_000_000);
    format!("{code:06}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spake2Role {
    Client,
    Host,
}

enum PairState {
    Init {
        spake: Spake2<Ed25519Group>,
        local_pake_msg: Vec<u8>,
    },
    AwaitingPeerPake {
        spake: Spake2<Ed25519Group>,
        local_pake_msg: Vec<u8>,
    },
    AwaitingPeerConfirm {
        shared_key: Zeroizing<[u8; 32]>,
        expected_peer_mac: Zeroizing<[u8; CONFIRM_MAC_LEN]>,
    },
    Confirmed {
        shared_key: Zeroizing<[u8; 32]>,
    },
    Failed,
}

/// SPAKE2 (Ed25519Group) pairing session over a 6-digit PIN with explicit mutual
/// transcript confirmation HMACs (`HMAC-SHA256` over `BLAKE2s256` transcript).
pub struct Spake2Pairer {
    role: Spake2Role,
    client_id: Vec<u8>,
    host_id: Vec<u8>,
    state: PairState,
}

impl Spake2Pairer {
    /// Creates a new Client-side (Party A) SPAKE2 pairing session.
    pub fn new_client(pin: &str, client_id: &[u8], host_id: &[u8]) -> Result<Self, CryptoError> {
        validate_pairing_pin(pin)?;
        let (spake, local_pake_msg) = Spake2::<Ed25519Group>::start_a(
            &Password::new(pin.as_bytes()),
            &Identity::new(client_id),
            &Identity::new(host_id),
        );
        Ok(Self {
            role: Spake2Role::Client,
            client_id: client_id.to_vec(),
            host_id: host_id.to_vec(),
            state: PairState::Init {
                spake,
                local_pake_msg,
            },
        })
    }

    /// Creates a new Host-side (Party B) SPAKE2 pairing session.
    pub fn new_host(pin: &str, client_id: &[u8], host_id: &[u8]) -> Result<Self, CryptoError> {
        validate_pairing_pin(pin)?;
        let (spake, local_pake_msg) = Spake2::<Ed25519Group>::start_b(
            &Password::new(pin.as_bytes()),
            &Identity::new(client_id),
            &Identity::new(host_id),
        );
        Ok(Self {
            role: Spake2Role::Host,
            client_id: client_id.to_vec(),
            host_id: host_id.to_vec(),
            state: PairState::Init {
                spake,
                local_pake_msg,
            },
        })
    }

    pub fn role(&self) -> Spake2Role {
        self.role
    }

    pub fn is_confirmed(&self) -> bool {
        matches!(self.state, PairState::Confirmed { .. })
    }

    fn compute_transcript(&self, local_pake: &[u8], peer_pake: &[u8]) -> [u8; 32] {
        let (p_a, p_b) = match self.role {
            Spake2Role::Client => (local_pake, peer_pake),
            Spake2Role::Host => (peer_pake, local_pake),
        };
        let mut hasher = Blake2s256::new();
        hasher.update(TRANSCRIPT_DOMAIN);
        hasher.update((self.client_id.len() as u32).to_le_bytes());
        hasher.update(&self.client_id);
        hasher.update((self.host_id.len() as u32).to_le_bytes());
        hasher.update(&self.host_id);
        hasher.update((p_a.len() as u32).to_le_bytes());
        hasher.update(p_a);
        hasher.update((p_b.len() as u32).to_le_bytes());
        hasher.update(p_b);
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    fn derive_keys_and_macs(
        &self,
        raw_spake_key: &[u8],
        transcript: &[u8; 32],
    ) -> Result<DerivedPairKeys, CryptoError> {
        let hk = Hkdf::<Sha256>::new(Some(transcript), raw_spake_key);
        let mut shared_key = Zeroizing::new([0u8; 32]);
        let mut mac_key = Zeroizing::new([0u8; 32]);
        hk.expand(HKDF_INFO_SHARED_KEY, shared_key.as_mut())
            .map_err(|_| CryptoError::HandshakeFailed("HKDF expand failed".to_owned()))?;
        hk.expand(HKDF_INFO_CONFIRM_KEY, mac_key.as_mut())
            .map_err(|_| CryptoError::HandshakeFailed("HKDF expand failed".to_owned()))?;

        let mac_c2h = compute_confirm_mac(&mac_key, CONFIRM_LABEL_C2H, transcript);
        let mac_h2c = compute_confirm_mac(&mac_key, CONFIRM_LABEL_H2C, transcript);

        let (local_mac, expected_peer_mac) = match self.role {
            Spake2Role::Client => (mac_c2h, mac_h2c),
            Spake2Role::Host => (mac_h2c, mac_c2h),
        };
        Ok(DerivedPairKeys {
            shared_key,
            local_mac,
            expected_peer_mac,
        })
    }
}

struct DerivedPairKeys {
    shared_key: Zeroizing<[u8; 32]>,
    local_mac: Zeroizing<[u8; CONFIRM_MAC_LEN]>,
    expected_peer_mac: Zeroizing<[u8; CONFIRM_MAC_LEN]>,
}

fn compute_confirm_mac(
    mac_key: &[u8; 32],
    label: &[u8],
    transcript: &[u8; 32],
) -> Zeroizing<[u8; CONFIRM_MAC_LEN]> {
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("HMAC-SHA256 accepts 32-byte key");
    mac.update(label);
    mac.update(transcript);
    let digest = mac.finalize().into_bytes();
    let mut out = Zeroizing::new([0u8; CONFIRM_MAC_LEN]);
    out.copy_from_slice(&digest);
    out
}

impl Spake2PairingSession for Spake2Pairer {
    fn start_message(&mut self) -> Result<Vec<u8>, CryptoError> {
        let prev = core::mem::replace(&mut self.state, PairState::Failed);
        match prev {
            PairState::Init {
                spake,
                local_pake_msg,
            } => {
                let mut wire = Vec::with_capacity(1 + local_pake_msg.len());
                wire.push(MSG_TAG_PAKE);
                wire.extend_from_slice(&local_pake_msg);
                self.state = PairState::AwaitingPeerPake {
                    spake,
                    local_pake_msg,
                };
                Ok(wire)
            }
            _ => Err(CryptoError::HandshakeFailed(
                "start_message already called or session finalized".to_owned(),
            )),
        }
    }

    fn process_peer_message(&mut self, peer_msg: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if peer_msg.is_empty() {
            self.state = PairState::Failed;
            return Err(CryptoError::HandshakeFailed(
                "empty SPAKE2 peer message".to_owned(),
            ));
        }

        let tag = peer_msg[0];
        let body = &peer_msg[1..];
        let prev = core::mem::replace(&mut self.state, PairState::Failed);

        match (prev, tag) {
            // Sequential responder flow: received peer's PAKE before start_message() was called.
            // Finish SPAKE2 and emit combined [PAKE + Confirm] message.
            (
                PairState::Init {
                    spake,
                    local_pake_msg,
                },
                MSG_TAG_PAKE,
            ) => {
                let raw = Zeroizing::new(
                    spake
                        .finish(body)
                        .map_err(|e| CryptoError::HandshakeFailed(format!("SPAKE2 error: {e}")))?,
                );
                let transcript = self.compute_transcript(&local_pake_msg, body);
                let DerivedPairKeys {
                    shared_key,
                    local_mac,
                    expected_peer_mac,
                } = self.derive_keys_and_macs(&raw, &transcript)?;

                let pake_len = u16::try_from(local_pake_msg.len()).map_err(|_| {
                    CryptoError::HandshakeFailed("SPAKE2 message too large".to_owned())
                })?;
                let mut wire =
                    Vec::with_capacity(1 + 2 + local_pake_msg.len() + CONFIRM_MAC_LEN);
                wire.push(MSG_TAG_PAKE_AND_CONFIRM);
                wire.extend_from_slice(&pake_len.to_le_bytes());
                wire.extend_from_slice(&local_pake_msg);
                wire.extend_from_slice(local_mac.as_ref());

                self.state = PairState::AwaitingPeerConfirm {
                    shared_key,
                    expected_peer_mac,
                };
                Ok(wire)
            }

            // Parallel flow: both sides called start_message(); received peer's PAKE message.
            (
                PairState::AwaitingPeerPake {
                    spake,
                    local_pake_msg,
                },
                MSG_TAG_PAKE,
            ) => {
                let raw = Zeroizing::new(
                    spake
                        .finish(body)
                        .map_err(|e| CryptoError::HandshakeFailed(format!("SPAKE2 error: {e}")))?,
                );
                let transcript = self.compute_transcript(&local_pake_msg, body);
                let DerivedPairKeys {
                    shared_key,
                    local_mac,
                    expected_peer_mac,
                } = self.derive_keys_and_macs(&raw, &transcript)?;

                let mut wire = Vec::with_capacity(1 + CONFIRM_MAC_LEN);
                wire.push(MSG_TAG_CONFIRM);
                wire.extend_from_slice(local_mac.as_ref());

                self.state = PairState::AwaitingPeerConfirm {
                    shared_key,
                    expected_peer_mac,
                };
                Ok(wire)
            }

            // Sequential initiator flow: received combined [PAKE + Confirm] from responder.
            (
                PairState::AwaitingPeerPake {
                    spake,
                    local_pake_msg,
                },
                MSG_TAG_PAKE_AND_CONFIRM,
            ) => {
                if body.len() < 2 + CONFIRM_MAC_LEN {
                    return Err(CryptoError::HandshakeFailed(
                        "truncated SPAKE2 combined message".to_owned(),
                    ));
                }
                let pake_len = u16::from_le_bytes([body[0], body[1]]) as usize;
                if body.len() != 2 + pake_len + CONFIRM_MAC_LEN {
                    return Err(CryptoError::HandshakeFailed(
                        "malformed SPAKE2 combined message length".to_owned(),
                    ));
                }
                let peer_pake = &body[2..2 + pake_len];
                let peer_mac = &body[2 + pake_len..];

                let raw = Zeroizing::new(
                    spake
                        .finish(peer_pake)
                        .map_err(|e| CryptoError::HandshakeFailed(format!("SPAKE2 error: {e}")))?,
                );
                let transcript = self.compute_transcript(&local_pake_msg, peer_pake);
                let DerivedPairKeys {
                    shared_key,
                    local_mac,
                    expected_peer_mac,
                } = self.derive_keys_and_macs(&raw, &transcript)?;

                if !bool::from(expected_peer_mac.as_ref().ct_eq(peer_mac)) {
                    return Err(CryptoError::AuthFailed);
                }

                let mut wire = Vec::with_capacity(1 + CONFIRM_MAC_LEN);
                wire.push(MSG_TAG_CONFIRM);
                wire.extend_from_slice(local_mac.as_ref());

                self.state = PairState::Confirmed { shared_key };
                Ok(wire)
            }

            // Final confirmation verification step.
            (
                PairState::AwaitingPeerConfirm {
                    shared_key,
                    expected_peer_mac,
                },
                MSG_TAG_CONFIRM,
            ) => {
                if body.len() != CONFIRM_MAC_LEN {
                    return Err(CryptoError::HandshakeFailed(
                        "invalid SPAKE2 confirmation MAC length".to_owned(),
                    ));
                }
                if !bool::from(expected_peer_mac.as_ref().ct_eq(body)) {
                    return Err(CryptoError::AuthFailed);
                }
                self.state = PairState::Confirmed { shared_key };
                Ok(Vec::new())
            }

            _ => Err(CryptoError::HandshakeFailed(
                "unexpected SPAKE2 message for current session state".to_owned(),
            )),
        }
    }

    fn finalize_shared_key(&self) -> Result<[u8; 32], CryptoError> {
        match &self.state {
            PairState::Confirmed { shared_key } => Ok(**shared_key),
            PairState::Failed => Err(CryptoError::AuthFailed),
            _ => Err(CryptoError::HandshakeFailed(
                "SPAKE2 mutual confirmation not yet completed".to_owned(),
            )),
        }
    }
}

/// Outcome returned when recording a failed PIN verification attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinFailureOutcome {
    pub remaining_attempts: u8,
    pub pin_invalidated: bool,
    pub cooldown_secs: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct PeerAttemptRecord {
    consecutive_failures: u32,
    locked_until_secs: u64,
}

/// Anti-brute-force rate limiter for 6-digit SPAKE2 pairing PINs:
/// - Invalidates the active PIN immediately after `PIN_MAX_ATTEMPTS` (3) failures;
/// - Enforces `PIN_TTL_SECS` (120s) PIN expiry;
/// - Applies per-peer/source exponential backoff (`2^k` seconds, capped at `900s`).
#[derive(Debug)]
pub struct PinAttemptLimiter {
    active_pin: String,
    pin_expires_at_secs: u64,
    pin_failed_attempts: u8,
    pin_valid: bool,
    peers: HashMap<String, PeerAttemptRecord>,
}

impl Drop for PinAttemptLimiter {
    fn drop(&mut self) {
        self.active_pin.zeroize();
    }
}

impl PinAttemptLimiter {
    /// Creates a new limiter with a freshly generated 6-digit PIN valid for `PIN_TTL_SECS`.
    pub fn new(now_secs: u64) -> Self {
        let pin = generate_pairing_pin();
        Self {
            active_pin: pin,
            pin_expires_at_secs: now_secs.saturating_add(PIN_TTL_SECS),
            pin_failed_attempts: 0,
            pin_valid: true,
            peers: HashMap::new(),
        }
    }

    /// Creates a limiter initialized with an explicit 6-digit PIN.
    pub fn with_pin(pin: impl Into<String>, now_secs: u64) -> Result<Self, CryptoError> {
        let pin = pin.into();
        validate_pairing_pin(&pin)?;
        Ok(Self {
            active_pin: pin,
            pin_expires_at_secs: now_secs.saturating_add(PIN_TTL_SECS),
            pin_failed_attempts: 0,
            pin_valid: true,
            peers: HashMap::new(),
        })
    }

    /// Returns whether the active PIN is currently valid (not invalidated and not expired).
    pub fn is_pin_valid(&self, now_secs: u64) -> bool {
        self.pin_valid && now_secs < self.pin_expires_at_secs
    }

    /// Returns the active PIN string if valid at `now_secs`.
    pub fn active_pin(&self, now_secs: u64) -> Option<&str> {
        if self.is_pin_valid(now_secs) {
            Some(&self.active_pin)
        } else {
            None
        }
    }

    /// Remaining attempts allowed on the current PIN before automatic invalidation.
    pub fn remaining_pin_attempts(&self) -> u8 {
        if !self.pin_valid {
            0
        } else {
            PIN_MAX_ATTEMPTS.saturating_sub(self.pin_failed_attempts)
        }
    }

    /// Rotates to a fresh CSPRNG 6-digit PIN without clearing per-peer exponential backoff timers.
    pub fn rotate_pin(&mut self, now_secs: u64) -> String {
        let next = generate_pairing_pin();
        self.active_pin.zeroize();
        self.active_pin = next.clone();
        self.pin_expires_at_secs = now_secs.saturating_add(PIN_TTL_SECS);
        self.pin_failed_attempts = 0;
        self.pin_valid = true;
        next
    }

    /// Rotates to an explicit 6-digit PIN without clearing per-peer backoff timers.
    pub fn rotate_with_pin(
        &mut self,
        pin: impl Into<String>,
        now_secs: u64,
    ) -> Result<(), CryptoError> {
        let pin = pin.into();
        validate_pairing_pin(&pin)?;
        self.active_pin.zeroize();
        self.active_pin = pin;
        self.pin_expires_at_secs = now_secs.saturating_add(PIN_TTL_SECS);
        self.pin_failed_attempts = 0;
        self.pin_valid = true;
        Ok(())
    }

    /// Returns remaining cooldown seconds for `peer_key` at `now_secs` (0 if not locked).
    pub fn peer_cooldown_remaining(&self, peer_key: &str, now_secs: u64) -> u64 {
        self.peers
            .get(peer_key)
            .map(|rec| rec.locked_until_secs.saturating_sub(now_secs))
            .unwrap_or(0)
    }

    /// Checks whether `peer_key` is permitted to attempt pairing at `now_secs`.
    pub fn check_allowed(&self, peer_key: &str, now_secs: u64) -> Result<(), CryptoError> {
        let cooldown = self.peer_cooldown_remaining(peer_key, now_secs);
        if cooldown > 0 {
            return Err(CryptoError::RateLimited {
                cooldown_secs: cooldown,
            });
        }
        if !self.is_pin_valid(now_secs) {
            return Err(CryptoError::HandshakeFailed(
                "active pairing PIN is expired or invalidated".to_owned(),
            ));
        }
        Ok(())
    }

    /// Records a failed pairing attempt from `peer_key` at `now_secs`.
    ///
    /// - After `PIN_MAX_ATTEMPTS` (3) failures on the active PIN, invalidates the PIN immediately.
    /// - Once a peer reaches 3+ consecutive failures, triggers exponential backoff
    ///   `2^k` seconds (2s, 4s, 8s, ..., capped at 900s).
    pub fn record_failure(&mut self, peer_key: &str, now_secs: u64) -> PinFailureOutcome {
        self.pin_failed_attempts = self.pin_failed_attempts.saturating_add(1);
        let pin_invalidated = if self.pin_failed_attempts >= PIN_MAX_ATTEMPTS {
            self.pin_valid = false;
            self.active_pin.zeroize();
            true
        } else {
            false
        };

        let entry = self.peers.entry(peer_key.to_owned()).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);

        let cooldown_secs = if entry.consecutive_failures >= u32::from(PIN_MAX_ATTEMPTS) {
            let exponent = (entry.consecutive_failures - u32::from(PIN_MAX_ATTEMPTS) + 1).min(30);
            let secs = (1u64 << exponent).min(PIN_MAX_COOLDOWN_SECS);
            entry.locked_until_secs = now_secs.saturating_add(secs);
            secs
        } else {
            0
        };

        PinFailureOutcome {
            remaining_attempts: self.remaining_pin_attempts(),
            pin_invalidated,
            cooldown_secs,
        }
    }

    /// Records a successful pairing from `peer_key`, clearing its backoff state and
    /// consuming the one-time PIN.
    pub fn record_success(&mut self, peer_key: &str) {
        self.peers.remove(peer_key);
        self.pin_valid = false;
        self.active_pin.zeroize();
    }
}
