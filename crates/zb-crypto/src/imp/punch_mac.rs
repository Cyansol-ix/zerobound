use blake2::Blake2s256;
use hmac::{Mac, SimpleHmac};
use subtle::ConstantTimeEq;
use zb_proto::PunchProbePacket;

type HmacBlake2s = SimpleHmac<Blake2s256>;

#[inline]
fn encode_punch_prefix(pkt: &PunchProbePacket) -> [u8; 16] {
    let mut prefix = [0u8; 16];
    prefix[0] = pkt.channel_type;
    prefix[1] = pkt.msg_kind;
    prefix[2] = pkt.tier_hint;
    prefix[3] = pkt.flags;
    prefix[4..8].copy_from_slice(&pkt.candidate_id.to_le_bytes());
    prefix[8..12].copy_from_slice(&pkt.tx_ts_us32.to_le_bytes());
    prefix[12..16].copy_from_slice(&pkt.session_token.to_le_bytes());
    prefix
}

#[inline]
fn compute_punch_tag(key: &[u8; 32], pkt: &PunchProbePacket) -> [u8; 16] {
    let prefix = encode_punch_prefix(pkt);
    let mut mac = HmacBlake2s::new_from_slice(key).expect("HMAC-BLAKE2s accepts any 32-byte key");
    mac.update(&prefix);
    let digest = mac.finalize().into_bytes();
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&digest[..16]);
    tag
}

/// Computes HMAC-BLAKE2s-128 over `pkt[0..16]` and writes the 16-byte authentication tag
/// into `pkt.hmac_tag`. Performs zero heap allocations.
#[inline]
pub fn sign_punch_probe(key: &[u8; 32], pkt: &mut PunchProbePacket) {
    pkt.hmac_tag = compute_punch_tag(key, pkt);
}

/// Verifies `pkt.hmac_tag` against HMAC-BLAKE2s-128 over `pkt[0..16]` using
/// constant-time comparison (`subtle::ConstantTimeEq`). Performs zero heap allocations.
#[inline]
pub fn verify_punch_probe(key: &[u8; 32], pkt: &PunchProbePacket) -> bool {
    let expected = compute_punch_tag(key, pkt);
    bool::from(expected.ct_eq(&pkt.hmac_tag))
}
