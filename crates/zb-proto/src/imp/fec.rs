use thiserror::Error;

/// Errors returned by [`XorFecGroup`] encoding and single-shard recovery.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum FecError {
    #[error("FEC group must contain at least one data shard")]
    EmptyGroup,
    #[error("shard length {len} exceeds maximum u16 length {max}")]
    ShardTooLarge { len: usize, max: usize },
    #[error("destination buffer too small: expected at least {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },
    #[error("no shard is missing in recovery input")]
    NoMissingShard,
    #[error("cannot recover {missing} missing shards with single-parity XOR FEC")]
    TooManyMissing { missing: usize },
    #[error("parity packet is malformed or truncated (len={len}, expected>={expected})")]
    CorruptParity { len: usize, expected: usize },
}

/// Variable-length XOR Forward Error Correction (FEC) group encoder/decoder.
///
/// The generated parity shard stores `LENGTH_PREFIX_BYTES` (2 bytes LE) encoding the XOR
/// of all original shard lengths followed by the XOR of all shard payload bytes (implicitly
/// zero-padded to the longest shard). This preserves exact tail-shard lengths upon recovery
/// with zero heap allocation when using caller-provided buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XorFecGroup {
    data_shards: usize,
}

impl XorFecGroup {
    /// Two-byte little-endian length prefix stored at the start of the parity shard.
    pub const LENGTH_PREFIX_BYTES: usize = 2;

    /// Creates an [`XorFecGroup`] descriptor for `data_shards` (`K >= 1`).
    pub fn new(data_shards: usize) -> Result<Self, FecError> {
        if data_shards == 0 {
            return Err(FecError::EmptyGroup);
        }
        Ok(Self { data_shards })
    }

    /// Returns the configured data shard count `K`.
    #[inline]
    pub const fn data_shards(&self) -> usize {
        self.data_shards
    }

    /// Computes the required parity buffer byte length (`2 + max_shard_len`) for `shards`.
    pub fn parity_len(shards: &[&[u8]]) -> Result<usize, FecError> {
        if shards.is_empty() {
            return Err(FecError::EmptyGroup);
        }
        let mut max_len = 0usize;
        for &shard in shards {
            if shard.len() > u16::MAX as usize {
                return Err(FecError::ShardTooLarge {
                    len: shard.len(),
                    max: u16::MAX as usize,
                });
            }
            if shard.len() > max_len {
                max_len = shard.len();
            }
        }
        Ok(Self::LENGTH_PREFIX_BYTES + max_len)
    }

    /// Encodes a parity shard for `shards` directly into `parity_out` with zero heap allocation.
    pub fn encode_parity<'a>(
        shards: &[&[u8]],
        parity_out: &'a mut [u8],
    ) -> Result<&'a [u8], FecError> {
        let total_len = Self::parity_len(shards)?;
        if parity_out.len() < total_len {
            return Err(FecError::BufferTooSmall {
                expected: total_len,
                actual: parity_out.len(),
            });
        }

        let parity = &mut parity_out[..total_len];
        parity.fill(0);

        for &shard in shards {
            let len_le = (shard.len() as u16).to_le_bytes();
            parity[0] ^= len_le[0];
            parity[1] ^= len_le[1];
            xor_into(&mut parity[Self::LENGTH_PREFIX_BYTES..Self::LENGTH_PREFIX_BYTES + shard.len()], shard);
        }

        Ok(parity)
    }

    /// Instance wrapper around [`XorFecGroup::encode_parity`] that verifies `shards.len() == K`.
    pub fn encode<'a>(
        &self,
        shards: &[&[u8]],
        parity_out: &'a mut [u8],
    ) -> Result<&'a [u8], FecError> {
        if shards.len() != self.data_shards {
            return Err(if shards.is_empty() {
                FecError::EmptyGroup
            } else {
                FecError::BufferTooSmall {
                    expected: self.data_shards,
                    actual: shards.len(),
                }
            });
        }
        Self::encode_parity(shards, parity_out)
    }

    /// Recovers the single missing shard from `present_shards` and `parity` into `out_buf`
    /// in `O(K * len)` time with zero heap allocation.
    ///
    /// Returns `(missing_shard_index, recovered_slice)`.
    pub fn recover_missing<'a>(
        present_shards: &[Option<&[u8]>],
        parity: &[u8],
        out_buf: &'a mut [u8],
    ) -> Result<(usize, &'a [u8]), FecError> {
        if present_shards.is_empty() {
            return Err(FecError::EmptyGroup);
        }
        if parity.len() < Self::LENGTH_PREFIX_BYTES {
            return Err(FecError::CorruptParity {
                len: parity.len(),
                expected: Self::LENGTH_PREFIX_BYTES,
            });
        }

        let parity_payload = &parity[Self::LENGTH_PREFIX_BYTES..];

        let mut missing_idx = None;
        let mut missing_count = 0usize;
        for (idx, item) in present_shards.iter().enumerate() {
            if let Some(shard) = item {
                if shard.len() > u16::MAX as usize {
                    return Err(FecError::ShardTooLarge {
                        len: shard.len(),
                        max: u16::MAX as usize,
                    });
                }
                if shard.len() > parity_payload.len() {
                    return Err(FecError::CorruptParity {
                        len: parity.len(),
                        expected: Self::LENGTH_PREFIX_BYTES + shard.len(),
                    });
                }
            } else {
                missing_idx = Some(idx);
                missing_count += 1;
            }
        }

        if missing_count == 0 {
            return Err(FecError::NoMissingShard);
        }
        if missing_count > 1 {
            return Err(FecError::TooManyMissing {
                missing: missing_count,
            });
        }

        let target_idx = missing_idx.expect("missing_count == 1 guarantees Some");

        let mut len_le = [parity[0], parity[1]];
        for (idx, item) in present_shards.iter().enumerate() {
            if idx == target_idx {
                continue;
            }
            if let Some(shard) = item {
                let s_le = (shard.len() as u16).to_le_bytes();
                len_le[0] ^= s_le[0];
                len_le[1] ^= s_le[1];
            }
        }
        let recovered_len = u16::from_le_bytes(len_le) as usize;

        if parity_payload.len() < recovered_len {
            return Err(FecError::CorruptParity {
                len: parity.len(),
                expected: Self::LENGTH_PREFIX_BYTES + recovered_len,
            });
        }
        if out_buf.len() < recovered_len {
            return Err(FecError::BufferTooSmall {
                expected: recovered_len,
                actual: out_buf.len(),
            });
        }

        let recovered = &mut out_buf[..recovered_len];
        recovered.copy_from_slice(&parity_payload[..recovered_len]);

        for (idx, item) in present_shards.iter().enumerate() {
            if idx == target_idx {
                continue;
            }
            if let Some(shard) = item {
                let overlap = shard.len().min(recovered_len);
                xor_into(&mut recovered[..overlap], &shard[..overlap]);
            }
        }

        Ok((target_idx, recovered))
    }

    /// Instance wrapper around [`XorFecGroup::recover_missing`] verifying `present_shards.len() == K`.
    pub fn recover<'a>(
        &self,
        present_shards: &[Option<&[u8]>],
        parity: &[u8],
        out_buf: &'a mut [u8],
    ) -> Result<(usize, &'a [u8]), FecError> {
        if present_shards.len() != self.data_shards {
            return Err(if present_shards.is_empty() {
                FecError::EmptyGroup
            } else {
                FecError::BufferTooSmall {
                    expected: self.data_shards,
                    actual: present_shards.len(),
                }
            });
        }
        Self::recover_missing(present_shards, parity, out_buf)
    }

    /// Convenience `alloc`-gated wrapper that allocates and returns the encoded parity packet.
    #[cfg(feature = "alloc")]
    pub fn encode_parity_vec(shards: &[&[u8]]) -> Result<alloc::vec::Vec<u8>, FecError> {
        let len = Self::parity_len(shards)?;
        let mut out = alloc::vec![0u8; len];
        Self::encode_parity(shards, &mut out)?;
        Ok(out)
    }

    /// Convenience `alloc`-gated wrapper that allocates and returns `(missing_idx, recovered_bytes)`.
    #[cfg(feature = "alloc")]
    pub fn recover_missing_vec(
        present_shards: &[Option<&[u8]>],
        parity: &[u8],
    ) -> Result<(usize, alloc::vec::Vec<u8>), FecError> {
        if parity.len() < Self::LENGTH_PREFIX_BYTES {
            return Err(FecError::CorruptParity {
                len: parity.len(),
                expected: Self::LENGTH_PREFIX_BYTES,
            });
        }
        let max_recovered = parity.len() - Self::LENGTH_PREFIX_BYTES;
        let mut out = alloc::vec![0u8; max_recovered];
        let (idx, recovered) = Self::recover_missing(present_shards, parity, &mut out)?;
        let exact_len = recovered.len();
        out.truncate(exact_len);
        Ok((idx, out))
    }
}

#[inline]
fn xor_into(dst: &mut [u8], src: &[u8]) {
    debug_assert_eq!(dst.len(), src.len());
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= s;
    }
}
