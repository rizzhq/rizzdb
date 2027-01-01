//! Damerau-Levenshtein distance-1 automaton and per-block 1024-bit Bloom filter for sub-millisecond
//! fuzzy/typo matching across both disk segments and in-memory deltas (`docs/internals/indexes-and-segments.md`).

use super::hash_term32;

/// Size of each per-block Bloom filter in bytes (`1024` bits / 128 terms = 8 bits/term, ~2.17%
/// false-positive rate with `BLOOM_HASHES = 5`).
pub(crate) const BLOCK_BLOOM_BYTES: usize = 128;

const BLOOM_BITS: u32 = (BLOCK_BLOOM_BYTES * 8) as u32;
const BLOOM_MASK: u32 = BLOOM_BITS - 1;
const BLOOM_HASHES: u32 = 5;

/// Normalized ASCII token alphabet emitted by [`super::tokenize`].
const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Fixed-size 1024-bit Bloom filter attached to each 128-term front-coded dictionary block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockBloom(pub(crate) [u8; BLOCK_BLOOM_BYTES]);

impl Default for BlockBloom {
    fn default() -> Self {
        Self([0u8; BLOCK_BLOOM_BYTES])
    }
}

/// Secondary independent 32-bit hash for Kirsch-Mitzenmacher double hashing (`h1 + i * h2`).
#[inline]
fn hash_term32_alt(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5 ^ (bytes.len() as u32).wrapping_mul(0x9e37_79b1);
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846c_a68b);
    h ^= h >> 16;
    h | 1 // odd stride guarantees full period mod 1024
}

impl BlockBloom {
    #[inline]
    pub(crate) fn insert_bytes(&mut self, bytes: &[u8]) {
        let h1 = hash_term32(bytes);
        let h2 = hash_term32_alt(bytes);
        for i in 0..BLOOM_HASHES {
            let bit = h1.wrapping_add(i.wrapping_mul(h2)) & BLOOM_MASK;
            self.0[(bit >> 3) as usize] |= 1u8 << (bit & 7);
        }
    }

    #[inline]
    pub(crate) fn may_contain_bytes(&self, bytes: &[u8]) -> bool {
        let h1 = hash_term32(bytes);
        let h2 = hash_term32_alt(bytes);
        for i in 0..BLOOM_HASHES {
            let bit = h1.wrapping_add(i.wrapping_mul(h2)) & BLOOM_MASK;
            if (self.0[(bit >> 3) as usize] & (1u8 << (bit & 7))) == 0 {
                return false;
            }
        }
        true
    }

    #[inline]
    pub(crate) fn may_contain(&self, term: &str) -> bool {
        self.may_contain_bytes(term.as_bytes())
    }
}

/// Invokes `visit(candidate_str)` for every ASCII string within Damerau-Levenshtein distance 1
/// of `tok` (`tok.len() <= 30`) using a single reusable stack buffer (zero heap allocations).
///
/// Emits edits sharing `tok[0]` first (best dictionary block locality), then edits changing
/// `tok[0]`. Stops early if `visit` returns `false`.
pub(crate) fn for_each_edit_distance_one<F>(tok: &str, mut visit: F)
where
    F: FnMut(&str) -> bool,
{
    let tb = tok.as_bytes();
    let len = tb.len();
    if len == 0 || len > 30 || !tok.is_ascii() {
        return;
    }
    let mut buf = [0u8; 32];

    // --- Pass 1: Same-first-char edits (best sparse-index & block-cache locality) ---
    // 1a. Deletions at index >= 1
    for i in 1..len {
        buf[..i].copy_from_slice(&tb[..i]);
        buf[i..len - 1].copy_from_slice(&tb[i + 1..]);
        if let Ok(s) = std::str::from_utf8(&buf[..len - 1])
            && !visit(s)
        {
            return;
        }
    }
    // 1b. Adjacent transpositions at index >= 1
    for i in 1..len.saturating_sub(1) {
        if tb[i] != tb[i + 1] {
            buf[..len].copy_from_slice(tb);
            buf.swap(i, i + 1);
            if let Ok(s) = std::str::from_utf8(&buf[..len])
                && !visit(s)
            {
                return;
            }
        }
    }
    // 1c. Substitutions at index >= 1
    buf[..len].copy_from_slice(tb);
    for i in 1..len {
        let orig = tb[i];
        for &ch in ALPHABET {
            if ch != orig {
                buf[i] = ch;
                if let Ok(s) = std::str::from_utf8(&buf[..len])
                    && !visit(s)
                {
                    return;
                }
            }
        }
        buf[i] = orig;
    }
    // 1d. Insertions at index >= 1 (including at `len`)
    for i in 1..=len {
        buf[..i].copy_from_slice(&tb[..i]);
        buf[i + 1..=len].copy_from_slice(&tb[i..]);
        for &ch in ALPHABET {
            buf[i] = ch;
            if let Ok(s) = std::str::from_utf8(&buf[..=len])
                && !visit(s)
            {
                return;
            }
        }
    }

    // --- Pass 2: Different-first-char edits (at most 73 exact points) ---
    // 2a. Deletion at index 0
    if len > 1 && !visit(&tok[1..]) {
        return;
    }
    // 2b. Transposition of (0, 1)
    if len >= 2 && tb[0] != tb[1] {
        buf[..len].copy_from_slice(tb);
        buf.swap(0, 1);
        if let Ok(s) = std::str::from_utf8(&buf[..len])
            && !visit(s)
        {
            return;
        }
    }
    // 2c. Substitution at index 0
    buf[..len].copy_from_slice(tb);
    for &ch in ALPHABET {
        if ch != tb[0] {
            buf[0] = ch;
            if let Ok(s) = std::str::from_utf8(&buf[..len])
                && !visit(s)
            {
                return;
            }
        }
    }
    // 2d. Insertion at index 0
    buf[1..=len].copy_from_slice(tb);
    for &ch in ALPHABET {
        buf[0] = ch;
        if let Ok(s) = std::str::from_utf8(&buf[..=len])
            && !visit(s)
        {
            return;
        }
    }
}

/// Returns `true` iff `a` and `b` are within Damerau-Levenshtein edit distance `<= 1` over
/// Unicode scalar values (handling arbitrary token lengths and non-ASCII text without allocation).
pub(crate) fn is_damerau_lev1_chars(a: &str, b: &str) -> bool {
    // At most one UTF-8 scalar (<= 4 bytes) can differ in length.
    if a.len().abs_diff(b.len()) > 4 {
        return false;
    }
    let mut ca = a.chars();
    let mut cb = b.chars();
    loop {
        match (ca.next(), cb.next()) {
            (Some(x), Some(y)) if x == y => {}
            (None, None) => return false,
            (Some(_), None) => return ca.next().is_none(),
            (None, Some(_)) => return cb.next().is_none(),
            (Some(x), Some(y)) => {
                let ra = ca.as_str();
                let rb = cb.as_str();
                // 1. Substitution: remaining suffixes match identically.
                if ra == rb {
                    return true;
                }
                // 2. Deletion from `a` (skip `x`): `ra` equals `y` + `rb`.
                if let Some(rest_a) = ra.strip_prefix(y)
                    && rest_a == rb
                {
                    return true;
                }
                // 3. Insertion into `a` (skip `y`): `rb` equals `x` + `ra`.
                if let Some(rest_b) = rb.strip_prefix(x)
                    && rest_b == ra
                {
                    return true;
                }
                // 4. Adjacent transposition: `ra` starts with `y`, `rb` starts with `x`, rest equal.
                if let Some(rest_a) = ra.strip_prefix(y)
                    && let Some(rest_b) = rb.strip_prefix(x)
                    && rest_a == rest_b
                {
                    return true;
                }
                return false;
            }
        }
    }
}
