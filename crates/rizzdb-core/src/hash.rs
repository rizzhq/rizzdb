//! In-memory hashing: a fast, non-cryptographic hasher for keys the engine builds itself.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// A fast non-cryptographic hasher for group keys and other in-memory tables (FxHash-style
/// multiply-rotate).
#[derive(Clone, Copy, Default)]
pub struct FxHasher(u64);

impl Hasher for FxHasher {
    fn finish(&self) -> u64 {
        // The multiply leaves low bits depending on low input bits only; the table picks
        // buckets from low bits, so rotate the well-mixed high bits down (as rustc-hash 2).
        self.0.rotate_left(26)
    }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl FxHasher {
    /// The raw state, without the rotation [`Hasher::finish`] applies.
    #[inline]
    #[must_use]
    pub fn state(self) -> u64 {
        self.0
    }

    /// The hash for a table that takes a bucket from the low bits and a tag from the high
    /// ones (a hash-grouping table). A write's multiply leaves each bit depending on the input bits
    /// below it only, so keys that differ in high bits alone (texts by their last bytes)
    /// differ in few bits of the state; the two halves of a full product, folded, depend on
    /// every bit.
    #[inline]
    #[must_use]
    pub fn folded(self) -> u64 {
        let m = u128::from(self.0) * 0x9e37_79b9_7f4a_7c15_u128;
        // The product's two halves.
        #[allow(clippy::cast_possible_truncation)]
        let (low, high) = (m as u64, (m >> 64) as u64);
        low ^ high
    }
}

/// A `HashMap` over [`FxHasher`].
pub type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;
