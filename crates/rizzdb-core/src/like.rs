//! SQL `LIKE` pattern compilation and fast byte-level matching shared by query and storage layers.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::{ColumnId, DataType, Error, Result, Value};

/// A compiled SQL `LIKE` pattern (`%` = 0+ chars, `_` = 1 char; Unicode scalar values; no
/// escape): built once for the rows it is tested on, it matches without a buffer per row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LikePattern {
    /// No wildcard: the text equals the pattern.
    Exact(String),
    /// No `_`: the text starts with `prefix`, ends with `suffix` after it, and holds the
    /// `middle` pieces in order between them.
    Pieces {
        /// Required literal prefix.
        prefix: String,
        /// Non-empty literal pieces required in order between `prefix` and `suffix`.
        middle: Vec<String>,
        /// Required literal suffix.
        suffix: String,
    },
    /// With `_`: the tokens, matched over the text's characters.
    Tokens(Vec<LikeToken>),
}

/// One token of a pattern with `_`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LikeToken {
    /// `%`.
    Any,
    /// `_`.
    One,
    /// Any other character.
    Char(char),
}

impl LikePattern {
    /// Compiles a SQL `LIKE` pattern string.
    pub fn new(pattern: &str) -> Self {
        if pattern.contains('_') {
            return Self::Tokens(
                pattern
                    .chars()
                    .map(|c| match c {
                        '%' => LikeToken::Any,
                        '_' => LikeToken::One,
                        c => LikeToken::Char(c),
                    })
                    .collect(),
            );
        }
        let mut pieces: Vec<&str> = pattern.split('%').collect();
        if pieces.len() == 1 {
            return Self::Exact(pattern.to_owned());
        }
        let suffix = pieces.pop().expect("two pieces or more").to_owned();
        let prefix = pieces.remove(0).to_owned();
        Self::Pieces {
            prefix,
            middle: pieces
                .into_iter()
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect(),
            suffix,
        }
    }

    /// Returns `Some(needle)` when the pattern is `%<needle>%` (a single non-empty substring with
    /// no prefix, suffix, or `_` wildcard), enabling whole-buffer search across contiguous chunks.
    pub fn single_substring(&self) -> Option<&[u8]> {
        match self {
            Self::Pieces {
                prefix,
                middle,
                suffix,
            } if prefix.is_empty() && suffix.is_empty() && middle.len() == 1 => {
                let bytes = middle[0].as_bytes();
                (!bytes.is_empty()).then_some(bytes)
            }
            _ => None,
        }
    }

    /// Whether `text` matches this pattern.
    pub fn matches(&self, text: &str) -> bool {
        self.matches_with_cancel(text, &mut || Ok(()))
            .unwrap_or(false)
    }

    /// Like [`LikePattern::matches`], polling `check_cancel` periodically so long wildcard
    /// evaluations remain cancellable.
    pub fn matches_with_cancel(
        &self,
        text: &str,
        check_cancel: &mut dyn FnMut() -> Result<()>,
    ) -> Result<bool> {
        match self {
            Self::Exact(p) => Ok(text == p),
            Self::Pieces {
                prefix,
                middle,
                suffix,
            } => {
                // Bytes: a piece is valid UTF-8, so it matches at character boundaries only.
                let Some(mut rest) = text.as_bytes().strip_prefix(prefix.as_bytes()) else {
                    return Ok(false);
                };
                // The leftmost place of each piece leaves the most text for the next ones.
                for piece in middle {
                    check_cancel()?;
                    match find_bytes(rest, piece.as_bytes()) {
                        Some(at) => rest = &rest[at + piece.len()..],
                        None => return Ok(false),
                    }
                }
                Ok(rest.ends_with(suffix.as_bytes()))
            }
            Self::Tokens(p) => match_tokens_cancellable(p, text, check_cancel),
        }
    }
}

fn match_token_segment_at(
    seg: &[LikeToken],
    text: &str,
    check_cancel: &mut dyn FnMut() -> Result<()>,
    ops: &mut usize,
) -> Result<Option<usize>> {
    let mut off = 0usize;
    for tok in seg {
        *ops += 1;
        if *ops >= 4096 {
            *ops = 0;
            check_cancel()?;
        }
        let Some(ch) = text[off..].chars().next() else {
            return Ok(None);
        };
        match tok {
            LikeToken::One => {}
            LikeToken::Char(c) if *c == ch => {}
            _ => return Ok(None),
        }
        off += ch.len_utf8();
    }
    Ok(Some(off))
}

fn strip_token_segment_suffix<'a>(
    seg: &[LikeToken],
    text: &'a str,
    check_cancel: &mut dyn FnMut() -> Result<()>,
    ops: &mut usize,
) -> Result<Option<&'a str>> {
    let mut end = text.len();
    for tok in seg.iter().rev() {
        *ops += 1;
        if *ops >= 4096 {
            *ops = 0;
            check_cancel()?;
        }
        let Some(ch) = text[..end].chars().next_back() else {
            return Ok(None);
        };
        match tok {
            LikeToken::One => {}
            LikeToken::Char(c) if *c == ch => {}
            _ => return Ok(None),
        }
        end -= ch.len_utf8();
    }
    Ok(Some(&text[..end]))
}

/// Finds the leftmost match of a `%`-free segment `seg` inside `text` and returns the byte offset
/// immediately after the match. Uses linear-time `find_bytes` whenever `seg` consists of optional
/// leading/trailing `_`s around a single literal run, and polls `check_cancel` for arbitrary
/// internal-`_` segments.
fn find_token_segment(
    seg: &[LikeToken],
    text: &str,
    check_cancel: &mut dyn FnMut() -> Result<()>,
) -> Result<Option<usize>> {
    if seg.is_empty() {
        return Ok(Some(0));
    }
    let lead_ones = seg
        .iter()
        .take_while(|t| matches!(t, LikeToken::One))
        .count();
    let trail_ones = seg[lead_ones..]
        .iter()
        .rev()
        .take_while(|t| matches!(t, LikeToken::One))
        .count();
    let core = &seg[lead_ones..seg.len() - trail_ones];

    // Skip `lead_ones` characters from the front of `text`.
    let mut start_byte = 0usize;
    for _ in 0..lead_ones {
        let Some(ch) = text[start_byte..].chars().next() else {
            return Ok(None);
        };
        start_byte += ch.len_utf8();
    }
    // Pure `_..._` segment.
    if core.is_empty() {
        return Ok(Some(start_byte));
    }
    // Trim `trail_ones` characters from the end of `text` to bound valid core end offsets.
    let mut max_end = text.len();
    for _ in 0..trail_ones {
        let Some(ch) = text[..max_end].chars().next_back() else {
            return Ok(None);
        };
        max_end -= ch.len_utf8();
    }
    if start_byte > max_end {
        return Ok(None);
    }

    // Fast linear-time path: `core` contains no internal `_` -> single literal run via Two-Way!
    if core.iter().all(|t| matches!(t, LikeToken::Char(_))) {
        let mut lit = String::with_capacity(core.len());
        for tok in core {
            if let LikeToken::Char(c) = tok {
                lit.push(*c);
            }
        }
        let Some(rel) = find_bytes(&text.as_bytes()[start_byte..max_end], lit.as_bytes()) else {
            return Ok(None);
        };
        let mut after = start_byte + rel + lit.len();
        for _ in 0..trail_ones {
            let Some(ch) = text[after..].chars().next() else {
                return Ok(None);
            };
            after += ch.len_utf8();
        }
        return Ok(Some(after));
    }

    // Both endpoints of `core` are literal characters (leading/trailing `_` were stripped).
    // Reject immediately in O(N) if either endpoint character is absent from the searchable slice.
    let search_slice = &text.as_bytes()[start_byte..max_end];
    if let Some(LikeToken::Char(first_ch)) = core.first() {
        let mut buf = [0u8; 4];
        if find_bytes(search_slice, first_ch.encode_utf8(&mut buf).as_bytes()).is_none() {
            return Ok(None);
        }
    }
    if let Some(LikeToken::Char(last_ch)) = core.last() {
        let mut buf = [0u8; 4];
        if find_bytes(search_slice, last_ch.encode_utf8(&mut buf).as_bytes()).is_none() {
            return Ok(None);
        }
    }

    // General internal-`_` segment: anchor on the longest literal run in `core` and poll cancel.
    let mut best_run_start = 0usize;
    let mut best_run_end = 0usize;
    let mut run_start = 0usize;
    while run_start < core.len() {
        if matches!(core[run_start], LikeToken::Char(_)) {
            let mut run_end = run_start + 1;
            while run_end < core.len() && matches!(core[run_end], LikeToken::Char(_)) {
                run_end += 1;
            }
            if run_end - run_start > best_run_end - best_run_start {
                best_run_start = run_start;
                best_run_end = run_end;
            }
            run_start = run_end;
        } else {
            run_start += 1;
        }
    }
    let mut anchor = String::with_capacity(best_run_end - best_run_start);
    for tok in &core[best_run_start..best_run_end] {
        if let LikeToken::Char(c) = tok {
            anchor.push(*c);
        }
    }
    let prefix_chars = best_run_start;
    let mut ops = 0usize;
    let mut search_from = start_byte;
    while search_from < max_end {
        ops += 1;
        if ops >= 4096 {
            ops = 0;
            check_cancel()?;
        }
        let Some(rel) = find_bytes(&text.as_bytes()[search_from..max_end], anchor.as_bytes())
        else {
            return Ok(None);
        };
        let anchor_byte = search_from + rel;
        // Walk back `prefix_chars` characters from `anchor_byte` to find candidate core start.
        let mut cand = anchor_byte;
        let mut ok = true;
        for _ in 0..prefix_chars {
            ops += 1;
            if ops >= 4096 {
                ops = 0;
                check_cancel()?;
            }
            if cand <= start_byte {
                ok = false;
                break;
            }
            let Some(ch) = text[start_byte..cand].chars().next_back() else {
                ok = false;
                break;
            };
            cand -= ch.len_utf8();
        }
        if ok
            && let Some(core_len) =
                match_token_segment_at(core, &text[cand..max_end], check_cancel, &mut ops)?
        {
            let mut after = cand + core_len;
            for _ in 0..trail_ones {
                let Some(ch) = text[after..].chars().next() else {
                    return Ok(None);
                };
                after += ch.len_utf8();
            }
            return Ok(Some(after));
        }
        let step = text[anchor_byte..].chars().next().map_or(1, char::len_utf8);
        search_from = anchor_byte + step;
    }
    Ok(None)
}

fn match_tokens_cancellable(
    p: &[LikeToken],
    text: &str,
    check_cancel: &mut dyn FnMut() -> Result<()>,
) -> Result<bool> {
    let mut ops = 0usize;
    let mut segments: Vec<&[LikeToken]> = p.split(|t| *t == LikeToken::Any).collect();
    if segments.len() == 1 {
        return Ok(
            match_token_segment_at(segments[0], text, check_cancel, &mut ops)? == Some(text.len()),
        );
    }
    let prefix = segments.remove(0);
    let suffix = segments.pop().expect("at least 2 segments");
    let Some(prefix_len) = match_token_segment_at(prefix, text, check_cancel, &mut ops)? else {
        return Ok(false);
    };
    let Some(mut rest) =
        strip_token_segment_suffix(suffix, &text[prefix_len..], check_cancel, &mut ops)?
    else {
        return Ok(false);
    };
    for seg in segments {
        check_cancel()?;
        if seg.is_empty() {
            continue;
        }
        match find_token_segment(seg, rest, check_cancel)? {
            Some(after) => rest = &rest[after..],
            None => return Ok(false),
        }
    }
    Ok(true)
}

/// A `LIKE` / `NOT LIKE` predicate pushed into a columnar scan so the scan can test stored
/// column bytes directly without materializing strings for non-matching rows.
///
/// SQL three-valued logic: `Value::Null` never matches, whether `negated` is `false` or `true`.
#[derive(Clone, Debug)]
pub struct TextFilter {
    /// Filtered column (of the table).
    pub column: ColumnId,
    /// Original SQL pattern string (for plan display).
    pub pattern_text: String,
    /// Compiled pattern.
    pub pattern: LikePattern,
    /// `false` for `LIKE`, `true` for `NOT LIKE`.
    pub negated: bool,
    /// The statement whose cancellation a long match polls (ADR-0080); a cancelled match
    /// fails the row, and the scan reports the cancellation at its next check.
    pub statement: crate::ctx::SharedResources,
}

impl PartialEq for TextFilter {
    fn eq(&self, other: &Self) -> bool {
        self.column == other.column
            && self.pattern_text == other.pattern_text
            && self.pattern == other.pattern
            && self.negated == other.negated
    }
}

impl Eq for TextFilter {}

impl TextFilter {
    /// Builds a `LIKE` (or `NOT LIKE` when `negated`) filter on `column`.
    pub fn like(column: ColumnId, pattern: &str, negated: bool) -> Self {
        Self {
            column,
            pattern_text: pattern.to_owned(),
            pattern: LikePattern::new(pattern),
            negated,
            statement: crate::ctx::SharedResources::default(),
        }
    }

    /// Checks that the filtered column is `DataType::Text`.
    ///
    /// # Errors
    ///
    /// `Error::TypeMismatch` if `data_type != DataType::Text`.
    pub fn validate(&self, data_type: DataType) -> Result<()> {
        if data_type != DataType::Text {
            return Err(Error::TypeMismatch {
                column: self.column,
            });
        }
        Ok(())
    }

    /// Whether a non-NULL string `s` satisfies this predicate.
    #[inline]
    pub fn matches_str(&self, s: &str) -> bool {
        let matched = if self.statement.is_some() {
            self.pattern
                .matches_with_cancel(s, &mut || self.statement.check_cancel())
                .unwrap_or(false)
        } else {
            self.pattern.matches(s)
        };
        matched ^ self.negated
    }

    /// Whether `value` satisfies this predicate (`Null` never matches).
    #[inline]
    pub fn matches(&self, value: &Value) -> bool {
        match value {
            Value::Text(s) => self.matches_str(s),
            _ => false,
        }
    }

    /// Returns `Some((needle, negated))` when the pattern is a single non-empty `%needle%`.
    #[inline]
    pub fn single_substring(&self) -> Option<(&[u8], bool)> {
        self.pattern.single_substring().map(|n| (n, self.negated))
    }
}

/// SWAR zero-byte detector: sets bit 7 (`0x80`) of each byte lane in `v` that equals `0`.
#[inline(always)]
const fn has_zero_byte(v: u64) -> u64 {
    v.wrapping_sub(0x0101_0101_0101_0101) & !v & 0x8080_8080_8080_8080
}

/// Computes the maximal suffix `(pos, period)` of `needle` under either normal or reversed order
/// for Crochemore-Perrin Two-Way substring search (`O(m)` time, `O(1)` space).
fn maximal_suffix(needle: &[u8], reverse: bool) -> (usize, usize) {
    let mut ms: isize = -1;
    let mut j: usize = 0;
    let mut k: usize = 1;
    let mut p: usize = 1;
    while j + k < needle.len() {
        let a = needle[j + k];
        let b = needle[(ms + k as isize) as usize];
        let less = if reverse { a > b } else { a < b };
        if less {
            j += k;
            k = 1;
            p = (j as isize - ms) as usize;
        } else if a == b {
            if k != p {
                k += 1;
            } else {
                j += p;
                k = 1;
            }
        } else {
            ms = j as isize;
            j = (ms + 1) as usize;
            k = 1;
            p = 1;
        }
    }
    ((ms + 1) as usize, p)
}

/// Worst-case `O(n + m)` time, `O(1)` space Crochemore-Perrin Two-Way substring search.
fn find_bytes_two_way(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let m = needle.len();
    let n = haystack.len();
    if m == 0 {
        return Some(0);
    }
    if m > n {
        return None;
    }
    let (l1, p1) = maximal_suffix(needle, false);
    let (l2, p2) = maximal_suffix(needle, true);
    let (ell, per) = if l1 >= l2 { (l1, p1) } else { (l2, p2) };

    if needle[..ell] == needle[per..per + ell] {
        let mut j = 0usize;
        let mut memory = 0usize;
        while j <= n - m {
            let mut i = ell.max(memory);
            while i < m && needle[i] == haystack[i + j] {
                i += 1;
            }
            if i >= m {
                let mut k = ell;
                while k > memory && needle[k - 1] == haystack[k - 1 + j] {
                    k -= 1;
                }
                if k <= memory {
                    return Some(j);
                }
                j += per;
                memory = m - per;
            } else {
                j += i - ell + 1;
                memory = 0;
            }
        }
    } else {
        let q = ell.max(m - ell) + 1;
        let mut j = 0usize;
        while j <= n - m {
            let mut i = ell;
            while i < m && needle[i] == haystack[i + j] {
                i += 1;
            }
            if i >= m {
                let mut k = ell;
                while k > 0 && needle[k - 1] == haystack[k - 1 + j] {
                    k -= 1;
                }
                if k == 0 {
                    return Some(j);
                }
                j += q;
            } else {
                j += i - ell + 1;
            }
        }
    }
    None
}

/// Finds the first occurrence of non-empty `needle` in `haystack` using 8-byte SWAR screening
/// with an automatic worst-case `O(n + m)` Crochemore-Perrin Two-Way fallback for adversarial
/// inputs.
#[inline]
pub fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 {
        return Some(0);
    }
    let limit = haystack.len().checked_sub(nlen)?;
    let first = needle[0];
    if nlen == 1 {
        let splat = u64::from_ne_bytes([first; 8]);
        let mut i = 0usize;
        while i + 8 <= haystack.len() {
            let w = u64::from_le_bytes(haystack[i..i + 8].try_into().expect("8 bytes"));
            let m = has_zero_byte(w ^ splat);
            if m != 0 {
                return Some(i + (m.trailing_zeros() as usize >> 3));
            }
            i += 8;
        }
        while i < haystack.len() {
            if haystack[i] == first {
                return Some(i);
            }
            i += 1;
        }
        return None;
    }

    let last_off = nlen - 1;
    let last = needle[last_off];
    let first_splat = u64::from_ne_bytes([first; 8]);
    let last_splat = u64::from_ne_bytes([last; 8]);
    let mid = &needle[1..last_off];
    // Budget for SWAR false-positive verifications before switching to guaranteed O(n + m)
    // Two-Way search.
    let mut verify_budget = haystack.len().max(64);
    let mut i = 0usize;
    while i + 8 <= limit + 1 {
        let w1 = u64::from_le_bytes(haystack[i..i + 8].try_into().expect("8 bytes"));
        let w2 = u64::from_le_bytes(
            haystack[i + last_off..i + last_off + 8]
                .try_into()
                .expect("8 bytes"),
        );
        let mut hits = has_zero_byte(w1 ^ first_splat) & has_zero_byte(w2 ^ last_splat);
        while hits != 0 {
            let lane = hits.trailing_zeros() as usize >> 3;
            let at = i + lane;
            // `has_zero_byte` can borrow across an adjacent `0x00, 0x01` lane pair, producing a
            // spurious bit on the `0x01` lane; always confirm the endpoint bytes on candidate hits.
            if haystack[at] == first
                && haystack[at + last_off] == last
                && (mid.is_empty() || haystack[at + 1..at + last_off] == *mid)
            {
                return Some(at);
            }
            if mid.len() >= verify_budget {
                return find_bytes_two_way(&haystack[at + 1..], needle).map(|rel| at + 1 + rel);
            }
            verify_budget -= mid.len();
            hits &= hits - 1;
        }
        i += 8;
    }
    while i <= limit {
        if haystack[i] == first && haystack[i + last_off] == last {
            if mid.is_empty() || haystack[i + 1..i + last_off] == *mid {
                return Some(i);
            }
            if mid.len() >= verify_budget {
                return find_bytes_two_way(&haystack[i + 1..], needle).map(|rel| i + 1 + rel);
            }
            verify_budget -= mid.len();
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_bytes_handles_short_long_and_boundaries() {
        assert_eq!(find_bytes(b"hello world", b"world"), Some(6));
        assert_eq!(find_bytes(b"hello world", b"h"), Some(0));
        assert_eq!(find_bytes(b"hello world", b"d"), Some(10));
        assert_eq!(find_bytes(b"hello world", b"z"), None);
        assert_eq!(find_bytes(b"ab", b"abc"), None);
        assert_eq!(find_bytes(b"aaaaaaaaab", b"ab"), Some(8));
        let long = format!("{}kiba{}", "x".repeat(137), "y".repeat(23));
        assert_eq!(find_bytes(long.as_bytes(), b"kiba"), Some(137));
        assert_eq!(find_bytes(long.as_bytes(), b"kibz"), None);
    }

    #[test]
    fn single_substring_detection() {
        assert_eq!(
            LikePattern::new("%kiba%").single_substring(),
            Some(&b"kiba"[..])
        );
        assert_eq!(
            LikePattern::new("%%kiba%%").single_substring(),
            Some(&b"kiba"[..])
        );
        assert_eq!(LikePattern::new("kiba%").single_substring(), None);
        assert_eq!(LikePattern::new("%kiba").single_substring(), None);
        assert_eq!(LikePattern::new("%a%b%").single_substring(), None);
        assert_eq!(LikePattern::new("%a_b%").single_substring(), None);
        assert_eq!(LikePattern::new("%%").single_substring(), None);
    }

    #[test]
    fn adversarial_like_patterns_finish_in_linear_time() {
        let hay = "a".repeat(200_000);
        let needle = format!("{}ba", "a".repeat(100_000));
        assert_eq!(find_bytes(hay.as_bytes(), needle.as_bytes()), None);
        let hay_hit = format!("{hay}ba");
        assert_eq!(
            find_bytes(hay_hit.as_bytes(), needle.as_bytes()),
            Some(100_000)
        );
        // `_%` + long literal run must also stay linear via segment Two-Way matching.
        let pat = LikePattern::new(&format!("_%{}b", "a".repeat(100_000)));
        assert!(!pat.matches(&hay));
        assert!(pat.matches(&format!("x{}b", "a".repeat(100_000))));
        // Internal `_` segment rejects in O(N) when endpoint literal is absent, and polls
        // cancellation cleanly when endpoints exist and the search enters the candidate loop.
        let pat_internal = LikePattern::new(&format!("%{}b_%", "aa_".repeat(32)));
        assert!(!pat_internal.matches(&hay));
        let hay_with_bc = format!("{hay}bc");
        let mut calls = 0usize;
        let res = pat_internal.matches_with_cancel(&hay_with_bc, &mut || {
            calls += 1;
            if calls >= 2 {
                return Err(Error::QueryCancelled {
                    kind: crate::CancelKind::UserRequest,
                    reason: "test".to_owned(),
                });
            }
            Ok(())
        });
        assert!(matches!(res, Err(Error::QueryCancelled { .. })));
    }

    #[test]
    fn find_bytes_swar_borrow_false_positives_rejected() {
        // Classic SWAR borrow case: `b'4' ^ b'4' == 0x00` followed by `b'5' ^ b'4' == 0x01`
        // causes `has_zero_byte(w1 ^ '4')` to set bit 7 on the `'5'` lane too.
        assert_eq!(find_bytes(b"lpha_4501", b"40"), None);
        assert!(!LikePattern::new("%_40%").matches("alpha_4501"));
        assert!(LikePattern::new("%_40%").matches("alpha_0040"));

        for pad in 0..16usize {
            let prefix = "z".repeat(pad);
            // 2-byte needle `[a, b]` against `[a, a^1, b]` at every 8-byte lane alignment.
            let hay2 = format!("{prefix}450123456789");
            assert_eq!(
                find_bytes(hay2.as_bytes(), b"40"),
                None,
                "pad={pad}: 2-byte SWAR borrow false positive on {hay2:?}"
            );
            // 3-byte needle `[a, m, b]` against `[a, a^1, m, b]` at every alignment.
            let hay3 = format!("{prefix}45x012345678");
            assert_eq!(
                find_bytes(hay3.as_bytes(), b"4x0"),
                None,
                "pad={pad}: 3-byte SWAR borrow false positive on {hay3:?}"
            );
            // True hit after a borrow decoy must still be found at the exact offset.
            let hay_after = format!("{prefix}450xyz40");
            assert_eq!(
                find_bytes(hay_after.as_bytes(), b"40"),
                Some(pad + 6),
                "pad={pad}: true hit after decoy"
            );
        }
    }
}
