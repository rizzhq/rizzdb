//! Damerau-Levenshtein distance-1 automaton and per-block 1024-bit Bloom filter for sub-millisecond
//! fuzzy/typo matching across both disk segments and in-memory deltas (`ADR-0046`).

use rizzdb_core::ctx::Resources;
use std::collections::BTreeMap;

use super::TermKey;
use super::bulk::hash_term32;
use super::tokenize::within_edit_distance_one;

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
    pub(crate) fn insert(&mut self, term: &str) {
        self.insert_bytes(term.as_bytes());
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

/// Bit-parallel Damerau-Levenshtein distance-≤-1 NFA state for query lengths `<= 30`.
///
/// Tracks:
/// - `exact_pos`: matched exact prefix `q[..exact_pos]` with 0 edits (`u8::MAX` = no 0-edit path)
/// - `err1_mask`: bit `j` (`0..=L`) is set iff prefix can reach `q[..j]` using 1 edit
/// - `trans_pos`: if `< L - 1`, we just consumed `q[trans_pos + 1]` from exact state `trans_pos`
///   and will reach `(trans_pos + 2, 1 edit)` on next byte `q[trans_pos]` (`u8::MAX` = none)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Lev1State {
    exact_pos: u8,
    err1_mask: u32,
    trans_pos: u8,
}

/// Zero-dependency Damerau-Levenshtein distance-1 automaton over normalized ASCII query bytes.
pub(crate) struct Lev1Automaton<'a> {
    query: &'a [u8],
}

impl<'a> Lev1Automaton<'a> {
    /// Creates an automaton for `query` (returns `None` if `query.len() > 30`).
    #[inline]
    pub(crate) fn new(query: &'a [u8]) -> Option<Self> {
        (query.len() <= 30).then_some(Self { query })
    }

    /// Initial state before reading any input byte (includes epsilon-deletion of `q[0]` into
    /// 1-edit state `1` when `L >= 1`).
    #[inline]
    pub(crate) fn start(&self) -> Lev1State {
        let err1 = if self.query.is_empty() { 0 } else { 1u32 << 1 };
        Lev1State {
            exact_pos: 0,
            err1_mask: err1,
            trans_pos: u8::MAX,
        }
    }

    /// Advances `state` by one byte `ch`.
    #[inline]
    pub(crate) fn accept(&self, state: Lev1State, ch: u8) -> Lev1State {
        let q = self.query;
        let len = q.len();
        let mut next_exact = u8::MAX;
        let mut next_err1 = 0u32;
        let mut next_trans = u8::MAX;

        // 1. Transitions from existing 1-edit states: must match `q[j]` exactly to reach `j + 1`.
        let mut mask = state.err1_mask;
        while mask != 0 {
            let j = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if j < len && q[j] == ch {
                next_err1 |= 1u32 << (j + 1);
            }
        }

        // 2. Complete pending adjacent transposition `T(i)` on `q[i]` -> `(i + 2, err=1)`.
        if state.trans_pos != u8::MAX {
            let i = state.trans_pos as usize;
            if i < len && q[i] == ch {
                next_err1 |= 1u32 << (i + 2);
            }
        }

        // 3. Transitions from 0-edit exact state `i`.
        if state.exact_pos != u8::MAX {
            let i = state.exact_pos as usize;
            // Insertion of `ch` before `q[i]`: stays at `i` with 1 edit used.
            next_err1 |= 1u32 << i;

            if i < len {
                if q[i] == ch {
                    // Exact match -> `i + 1` with 0 edits (plus epsilon-deletion of `q[i+1]`).
                    next_exact = (i + 1) as u8;
                    if i + 2 <= len {
                        next_err1 |= 1u32 << (i + 2);
                    }
                } else {
                    // Substitution of `q[i]` with `ch` -> `(i + 1, err=1)`.
                    next_err1 |= 1u32 << (i + 1);
                    // Start adjacent transposition if `ch == q[i + 1]`.
                    if i + 1 < len && q[i + 1] == ch {
                        next_trans = i as u8;
                    }
                }
            }
        }

        Lev1State {
            exact_pos: next_exact,
            err1_mask: next_err1,
            trans_pos: next_trans,
        }
    }

    /// Returns `true` if any suffix from `state` can reach an accepting state.
    #[inline]
    pub(crate) fn can_match(&self, state: Lev1State) -> bool {
        state.exact_pos != u8::MAX || state.err1_mask != 0 || state.trans_pos != u8::MAX
    }

    /// Returns `true` if `state` accepts the string consumed so far (distance ≤ 1).
    #[inline]
    pub(crate) fn is_match(&self, state: Lev1State) -> bool {
        let len = self.query.len();
        (state.exact_pos as usize == len) || ((state.err1_mask & (1u32 << len)) != 0)
    }

    /// Evaluates whether `candidate` is within Damerau-Levenshtein distance ≤ 1 of `self.query`.
    #[cfg(test)]
    pub(crate) fn matches(&self, candidate: &[u8]) -> bool {
        let mut st = self.start();
        for &b in candidate {
            st = self.accept(st, b);
            if !self.can_match(st) {
                return false;
            }
        }
        self.is_match(st)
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

/// Finds terms in an in-memory `BTreeMap` delta within Damerau-Levenshtein distance ≤ 1 of `tok`
/// without scanning unrelated vocabulary buckets.
pub(crate) fn collect_btree_typo_terms<'a, V, F>(
    postings: &'a BTreeMap<TermKey, V>,
    tok: &str,
    mut on_match: F,
    res: &dyn Resources,
) -> rizzdb_core::Result<()>
where
    F: FnMut(&'a str) -> bool,
{
    if postings.is_empty() {
        return Ok(());
    }
    // Small delta: fast range-bounded scan or exact probes.
    let tb = tok.as_bytes();
    if tb.len() <= 30 && tok.is_ascii() && postings.len() > 256 {
        // Point probes for all edit-distance-1 candidates: O(len * |Σ| * log|V|) with zero
        // heap String allocations, independent of |V|, emitted in deterministic lexicographic
        // order so in-memory and disk segments always agree on the top-MAX_TYPO_EXPANSIONS set.
        let mut found: Vec<&'a str> = Vec::new();
        for_each_edit_distance_one(tok, |cand| {
            if let Some((k, _)) = postings.get_key_value(cand) {
                found.push(k.as_ref());
            }
            true
        });
        found.sort_unstable();
        found.dedup();
        for term in found {
            if !on_match(term) {
                return Ok(());
            }
        }
        return Ok(());
    }

    // For tiny deltas (<= 256 terms) or very long tokens (> 30 chars), scan in lexicographic order.
    for (idx, term) in postings.keys().enumerate() {
        if (idx & 0xff) == 0 {
            res.check_cancel()?;
        }
        if within_edit_distance_one(tok, term.as_ref()) && !on_match(term.as_ref()) {
            return Ok(());
        }
    }
    Ok(())
}
