//! The per-run Bloom filter (LevelDB `util/bloom.cc`: double hashing, `k = bits_per_key × ln 2`,
//! `k` stored in the filter).
//!
//! Persisted layout (the run's filter block): `k: u8 | bits: u64 (a multiple of 64, ≥ 64) |
//! bits / 64 words u64`, little-endian. A key's hash is `h = xxh64(key, 0)`, `h1 = h as u32`,
//! `h2 = (h >> 32) as u32 | 1`; probe `i` (0 ≤ i < k) is bit `(h1 + i × h2) mod bits`, in
//! wrapping `u64` arithmetic. Bit `b` is bit `b % 64` of word `b / 64`.

use crate::hash::xxh64;

/// Most probes per key.
pub const MAX_PROBES: u8 = 30;

/// The filter hash of a key: `xxh64(key, seed 0)`.
pub fn key_hash(key: &[u8]) -> u64 {
    xxh64(key, 0)
}

/// The probe count for `bits_per_key`: `clamp(round(bits_per_key × ln 2), 1, 30)` (7 at 10).
pub fn probes(bits_per_key: u32) -> u8 {
    let k = (f64::from(bits_per_key) * std::f64::consts::LN_2).round();
    // Clamped to 1..=30 before the cast.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let k = k.clamp(1.0, f64::from(MAX_PROBES)) as u8;
    k
}

fn probe_bits(hash: u64, k: u8, bits: u64) -> impl Iterator<Item = u64> {
    let h1 = hash & 0xFFFF_FFFF;
    let h2 = (hash >> 32) | 1;
    (0..u64::from(k)).map(move |i| h1.wrapping_add(i.wrapping_mul(h2)) % bits)
}

/// A decoded filter: what a run handle pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BloomFilter {
    k: u8,
    bits: u64,
    words: Box<[u64]>,
}

impl BloomFilter {
    /// A filter over the hashes of a run's distinct keys: `bits = max(64,
    /// round_up_64(distinct × max(1, bits_per_key)))`, `k` from [`probes`]. Clamping to at least
    /// 1 bit per key matches `probes(0) == 1` and guarantees `RunHandle::open`'s
    /// `filter.bits() >= distinct_keys` invariant holds for any `bloom_bits_per_key` setting.
    pub fn build(hashes: &[u64], bits_per_key: u32) -> Self {
        let bpk = bits_per_key.max(1);
        let wanted = (hashes.len() as u64).saturating_mul(u64::from(bpk));
        let bits = wanted.div_ceil(64).max(1) * 64;
        let k = probes(bpk);
        let len = usize::try_from(bits / 64).expect("filter fits in memory");
        let mut words = vec![0u64; len].into_boxed_slice();
        for h in hashes {
            for b in probe_bits(*h, k, bits) {
                // `b < bits`, so the word index fits (`words.len() == bits / 64`).
                #[allow(clippy::cast_possible_truncation)]
                let w = (b / 64) as usize;
                words[w] |= 1 << (b % 64);
            }
        }
        Self { k, bits, words }
    }

    /// Whether a key with this hash may be in the run (`false`: certainly not).
    pub fn may_contain(&self, hash: u64) -> bool {
        probe_bits(hash, self.k, self.bits).all(|b| {
            // As in `build`.
            #[allow(clippy::cast_possible_truncation)]
            let w = (b / 64) as usize;
            self.words[w] & (1 << (b % 64)) != 0
        })
    }

    /// Probes per key.
    pub fn k(&self) -> u8 {
        self.k
    }

    /// Bits of the filter.
    pub fn bits(&self) -> u64 {
        self.bits
    }

    /// The encoded length.
    pub fn encoded_len(&self) -> usize {
        9 + self.words.len() * 8
    }

    /// Appends the persisted layout to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.push(self.k);
        out.extend_from_slice(&self.bits.to_le_bytes());
        for w in &self.words {
            out.extend_from_slice(&w.to_le_bytes());
        }
    }

    /// Decodes a filter block; the error names the failed rule. Total on any input.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let (&k, rest) = bytes.split_first().ok_or("filter truncated")?;
        if !(1..=MAX_PROBES).contains(&k) {
            return Err(format!("filter probe count {k}"));
        }
        let bits = u64::from_le_bytes(
            rest.get(..8)
                .ok_or("filter truncated")?
                .try_into()
                .expect("8 bytes"),
        );
        if bits < 64 || !bits.is_multiple_of(64) {
            return Err(format!("filter bit count {bits}"));
        }
        let body = &rest[8..];
        if body.len() as u64 != bits / 8 {
            return Err(format!(
                "filter of {bits} bits has {} bytes of words",
                body.len()
            ));
        }
        let words = body
            .as_chunks::<8>()
            .0
            .iter()
            .map(|w| u64::from_le_bytes(*w))
            .collect();
        Ok(Self { k, bits, words })
    }

    /// Heap bytes of the words (run metadata accounting).
    pub fn heap_bytes(&self) -> usize {
        self.words.len() * 8
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    use super::*;

    #[test]
    fn probe_counts_follow_bits_per_key() {
        assert_eq!(probes(10), 7);
        assert_eq!(probes(0), 1);
        assert_eq!(probes(1), 1);
        assert_eq!(probes(100), 30);
        let f = BloomFilter::build(&[], 10);
        assert_eq!((f.k(), f.bits()), (7, 64));
        let f = BloomFilter::build(&[1, 2, 3, 4, 5, 6, 7], 10);
        assert_eq!(f.bits(), 128, "70 bits round up to 128");
        let many: Vec<u64> = (1..=100).collect();
        let zero_bpk = BloomFilter::build(&many, 0);
        assert!(zero_bpk.bits() >= many.len() as u64);
        for &h in &many {
            assert!(zero_bpk.may_contain(h));
        }
    }

    /// The layout is the documented one, so the filter is reproducible from the spec.
    #[test]
    fn layout_is_frozen() {
        let f = BloomFilter::build(&[key_hash(b"a")], 10);
        let mut out = Vec::new();
        f.encode_into(&mut out);
        assert_eq!(out.len(), f.encoded_len());
        assert_eq!(out[0], 7);
        assert_eq!(&out[1..9], &64u64.to_le_bytes());
        let h = key_hash(b"a");
        let (h1, h2) = (h & 0xFFFF_FFFF, (h >> 32) | 1);
        let mut word = 0u64;
        for i in 0..7u64 {
            word |= 1 << (h1.wrapping_add(i.wrapping_mul(h2)) % 64);
        }
        assert_eq!(&out[9..17], &word.to_le_bytes());
        assert_eq!(BloomFilter::decode(&out), Ok(f));
    }

    #[test]
    fn decode_rejects_bad_blocks() {
        let mut ok = Vec::new();
        BloomFilter::build(&[1, 2, 3], 10).encode_into(&mut ok);
        assert!(BloomFilter::decode(&ok).is_ok());
        for cut in 0..ok.len() {
            assert!(BloomFilter::decode(&ok[..cut]).is_err(), "cut at {cut}");
        }
        let mut long = ok.clone();
        long.push(0);
        assert!(BloomFilter::decode(&long).is_err());
        for k in [0u8, 31, 255] {
            let mut bad = ok.clone();
            bad[0] = k;
            assert!(BloomFilter::decode(&bad).is_err(), "k {k}");
        }
        for bits in [0u64, 63, 65, 128] {
            let mut bad = ok.clone();
            bad[1..9].copy_from_slice(&bits.to_le_bytes());
            assert!(BloomFilter::decode(&bad).is_err(), "bits {bits}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

        /// No false negatives, whatever the keys and bits per key; decode round-trips.
        #[test]
        fn no_false_negatives(
            keys in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..12), 0..300),
            bits_per_key in 1u32..20,
        ) {
            let hashes: Vec<u64> = keys.iter().map(|k| key_hash(k)).collect();
            let f = BloomFilter::build(&hashes, bits_per_key);
            for k in &keys {
                prop_assert!(f.may_contain(key_hash(k)));
            }
            let mut out = Vec::new();
            f.encode_into(&mut out);
            prop_assert_eq!(BloomFilter::decode(&out), Ok(f));
        }

        /// Decoding is total on random bytes.
        #[test]
        fn decode_is_total(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
            let _ = BloomFilter::decode(&bytes);
        }
    }

    /// Exit criterion 9 input: at 10 bits per key the measured false-positive rate is within
    /// 0.5–1.5 % (expected about 0.8 %), for row keys and for text keys.
    #[test]
    fn false_positive_rate_at_ten_bits_per_key() {
        let seed = rizzdb_seed::env_seed().unwrap_or(7);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        for text in [false, true] {
            let key = |n: u64| {
                if text {
                    format!("customer-{n}").into_bytes()
                } else {
                    crate::key::row_key(n).to_vec()
                }
            };
            let base: u64 = rng.random_range(0..1 << 40);
            let n = 50_000u64;
            let hashes: Vec<u64> = (0..n).map(|i| key_hash(&key(base + 2 * i))).collect();
            let f = BloomFilter::build(&hashes, 10);
            let probes = 200_000u64;
            let fp = (0..probes)
                .filter(|i| f.may_contain(key_hash(&key(base + 2 * i + 1))))
                .count();
            let rate = fp as f64 / probes as f64;
            assert!(
                (0.005..=0.015).contains(&rate),
                "seed {seed}, text {text}: false-positive rate {rate}"
            );
        }
    }
}
