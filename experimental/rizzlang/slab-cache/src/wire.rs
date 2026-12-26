//! Track 2: 100% Safe Zero-Copy Wire Layouts (`RunHeader`, `RunFooter`, `BloomView`).
//!
//! Demonstrates RizzLang's zero-copy binary layout model in safe Rust using `zerocopy`
//! (`#[repr(C, packed)]` + `U32<LittleEndian>`/`U64<LittleEndian>` + `const` size assertions):
//! - **Zero allocation** on `RunHeader::view`, `RunFooter::view`, and `BloomView::view` (reads
//!   directly over pinned `SlabCache` bytes).
//! - **Zero panics** on arbitrary/corrupted byte buffers (verified across 100k+ random inputs).
//! - **Exact bit-for-bit compatibility** with `rizzdb_lsm::bloom::BloomFilter` persisted bytes
//!   and `crates/rizzdb-lsm/src/run.rs` header/footer layouts.

use std::mem::size_of;
use zerocopy::byteorder::little_endian::{U32 as LeU32, U64 as LeU64};
use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

pub const RUN_MAGIC: [u8; 8] = *b"RZRUN\0\0\x01";
pub const FOOTER_MAGIC: [u8; 4] = *b"RZRF";
pub const MIN_RUN_BYTES: u64 = 32 + 64;
pub const MAX_PROBES: u8 = 30;

/// Exact 32-byte `.run` file header (including Format 4 `header_crc` at bytes 28..32).
#[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C, packed)]
pub struct RunHeader {
    pub magic: [u8; 8],
    pub file_id: LeU64,
    pub tree: u8,
    pub format: u8,
    pub _pad0: [u8; 2],
    pub table_id: LeU32,
    pub index_id: LeU32,
    pub header_crc: LeU32,
}
const _: () = assert!(size_of::<RunHeader>() == 32);

/// Exact 64-byte `.run` file footer (`block_count: LeU32` — compile-time checked to 64 bytes!).
#[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C, packed)]
pub struct RunFooter {
    pub index_off: LeU64,
    pub index_len: LeU32,
    pub filter_off: LeU64,
    pub filter_len: LeU32,
    pub dir_len: LeU32,
    pub props_off: LeU64,
    pub props_len: LeU32,
    pub meta_crc: LeU32,
    pub block_count: LeU32,
    pub file_id: LeU64,
    pub magic: [u8; 4],
    pub footer_crc: LeU32,
}
const _: () = assert!(size_of::<RunFooter>() == 64);

/// Exact 9-byte Bloom filter block header (`k: u8 | bits: le<u64>`).
#[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C, packed)]
pub struct BloomHeader {
    pub k: u8,
    pub bits: LeU64,
}
const _: () = assert!(size_of::<BloomHeader>() == 9);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireErr {
    Truncated,
    InvalidMagic,
    FileIdMismatch,
    SectionOutOfBounds,
    InvalidProbeCount(u8),
    InvalidBitCount(u64),
    TooFewBitsForKeys { bits: u64, distinct_keys: u64 },
    LengthMismatch { expected: u64, actual: usize },
}

/// Fixed-point integer approximation of `clamp(round(bits_per_key * ln(2)), 1, 30)` (7 at 10).
/// Zero floating-point casts or platform rounding differences.
#[inline]
pub const fn probes_for(bits_per_key: u32) -> u8 {
    let scaled = ((bits_per_key as u64)
        .saturating_mul(693_147)
        .saturating_add(500_000))
        / 1_000_000;
    if scaled < 1 {
        1
    } else if scaled > MAX_PROBES as u64 {
        MAX_PROBES
    } else {
        scaled as u8
    }
}

impl RunHeader {
    /// Zero-copy, zero-allocation, panic-free header view.
    #[inline]
    pub fn view(bytes: &[u8]) -> Result<&Self, WireErr> {
        let (hdr, _) = Self::ref_from_prefix(bytes).map_err(|_| WireErr::Truncated)?;
        if hdr.magic != RUN_MAGIC {
            return Err(WireErr::InvalidMagic);
        }
        Ok(hdr)
    }
}

impl RunFooter {
    /// Zero-copy, zero-allocation, panic-free footer view + layout bounds check.
    #[inline]
    pub fn view_checked(bytes: &[u8], file_id: u64, file_len: u64) -> Result<&Self, WireErr> {
        if file_len < MIN_RUN_BYTES {
            return Err(WireErr::Truncated);
        }
        let (footer, _) = Self::ref_from_prefix(bytes).map_err(|_| WireErr::Truncated)?;
        if footer.magic != FOOTER_MAGIC {
            return Err(WireErr::InvalidMagic);
        }
        if footer.file_id.get() != file_id {
            return Err(WireErr::FileIdMismatch);
        }
        let footer_off = file_len - 64;
        let idx_end = footer
            .index_off
            .get()
            .checked_add(u64::from(footer.index_len.get()));
        let flt_end = footer
            .filter_off
            .get()
            .checked_add(u64::from(footer.filter_len.get()));
        let prp_end = footer
            .props_off
            .get()
            .checked_add(u64::from(footer.props_len.get()));
        match (idx_end, flt_end, prp_end) {
            (Some(ie), Some(fe), Some(pe))
                if ie <= footer_off && fe <= footer_off && pe <= footer_off =>
            {
                Ok(footer)
            }
            _ => Err(WireErr::SectionOutOfBounds),
        }
    }
}

/// Zero-copy borrowed Bloom filter directly over cached slab bytes (`0 B` heap allocation!).
#[derive(Clone, Copy, Debug)]
pub struct BloomView<'a> {
    k: u8,
    bits: u64,
    words: &'a [LeU64],
}

impl<'a> BloomView<'a> {
    /// Total, panic-free, zero-allocation view over persisted `rizzdb_lsm::bloom::BloomFilter` bytes.
    #[inline]
    pub fn view(bytes: &'a [u8], distinct_keys: u64) -> Result<Self, WireErr> {
        let (hdr, body) = BloomHeader::ref_from_prefix(bytes).map_err(|_| WireErr::Truncated)?;
        let k = hdr.k;
        if !(1..=MAX_PROBES).contains(&k) {
            return Err(WireErr::InvalidProbeCount(k));
        }
        let bits = hdr.bits.get();
        if bits < 64 || !bits.is_multiple_of(64) {
            return Err(WireErr::InvalidBitCount(bits));
        }
        if bits < distinct_keys {
            return Err(WireErr::TooFewBitsForKeys {
                bits,
                distinct_keys,
            });
        }
        let expected_bytes = bits / 8;
        if (body.len() as u64) != expected_bytes {
            return Err(WireErr::LengthMismatch {
                expected: expected_bytes,
                actual: body.len(),
            });
        }
        // Safe zero-copy slice cast (`LeU64` is `align(1)` + `FromBytes`).
        let words = <[LeU64]>::ref_from_bytes(body).map_err(|_| WireErr::LengthMismatch {
            expected: expected_bytes,
            actual: body.len(),
        })?;
        Ok(Self { k, bits, words })
    }

    #[inline]
    pub fn k(&self) -> u8 {
        self.k
    }

    #[inline]
    pub fn bits(&self) -> u64 {
        self.bits
    }

    /// Scalar double-hashing probe — bit-for-bit identical to `rizzdb_lsm::bloom::BloomFilter::may_contain`.
    #[inline]
    pub fn may_contain(&self, hash: u64) -> bool {
        let h1 = hash & 0xFFFF_FFFF;
        let h2 = (hash >> 32) | 1;
        let bits = self.bits;
        let is_pow2 = bits.is_power_of_two();
        let mask = bits.wrapping_sub(1);
        let words = self.words;
        let mut pos = h1;
        for _ in 0..self.k {
            let b = if is_pow2 { pos & mask } else { pos % bits };
            let w = (b / 64) as usize;
            let Some(word) = words.get(w) else {
                return false;
            };
            if (word.get() & (1u64 << (b & 63))) == 0 {
                return false;
            }
            pos = pos.wrapping_add(h2);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::RngExt;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;
    use rizzdb_lsm::bloom::{BloomFilter, key_hash, probes};

    #[test]
    fn fixed_point_probes_matches_production_f64_probes() {
        for bpk in 0..=100u32 {
            assert_eq!(
                probes_for(bpk),
                probes(bpk),
                "mismatch at bits_per_key={bpk}"
            );
        }
    }

    #[test]
    fn bloom_view_matches_production_bloom_filter_bit_for_bit() {
        let hashes: Vec<u64> = (0..10_000u64).map(|i| key_hash(&i.to_le_bytes())).collect();
        let prod = BloomFilter::build(&hashes, 10);
        let mut encoded = Vec::with_capacity(prod.encoded_len());
        prod.encode_into(&mut encoded);

        let view = BloomView::view(&encoded, hashes.len() as u64).expect("valid encoded filter");
        assert_eq!(view.k(), prod.k());
        assert_eq!(view.bits(), prod.bits());

        // Every inserted key must match (no false negatives).
        for &h in &hashes {
            assert!(view.may_contain(h));
        }
        // Negative probe agreement with production BloomFilter across 20,000 unseen keys.
        for i in 10_000..30_000u64 {
            let h = key_hash(&i.to_le_bytes());
            assert_eq!(view.may_contain(h), prod.may_contain(h));
        }
    }

    #[test]
    fn wire_decoders_are_total_and_panic_free_on_100k_corrupt_inputs() {
        let mut rng = ChaCha8Rng::seed_from_u64(0xB100_4242);
        let mut buf = [0u8; 128];
        for _ in 0..100_000 {
            let len = rng.random_range(0..=buf.len());
            for b in &mut buf[..len] {
                *b = rng.random();
            }
            let slice = &buf[..len];
            let _ = RunHeader::view(slice);
            let _ = RunFooter::view_checked(slice, 1, len as u64);
            if let Ok(v) = BloomView::view(slice, 0) {
                let _ = v.may_contain(rng.random());
            }
        }
    }
}
