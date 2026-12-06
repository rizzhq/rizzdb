//! SQL `LIKE` pattern compilation and fast byte-level matching shared by query and storage layers.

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
        match self {
            Self::Exact(p) => text == p,
            Self::Pieces {
                prefix,
                middle,
                suffix,
            } => {
                // Bytes: a piece is valid UTF-8, so it matches at character boundaries only.
                let Some(mut rest) = text.as_bytes().strip_prefix(prefix.as_bytes()) else {
                    return false;
                };
                // The leftmost place of each piece leaves the most text for the next ones.
                for piece in middle {
                    match find_bytes(rest, piece.as_bytes()) {
                        Some(at) => rest = &rest[at + piece.len()..],
                        None => return false,
                    }
                }
                rest.ends_with(suffix.as_bytes())
            }
            Self::Tokens(p) => {
                let first = |at: usize| text[at..].chars().next().expect("inside the text");
                let (mut ti, mut pi) = (0usize, 0usize);
                // The last `%`: its place in the pattern and where its match now ends.
                let mut star: Option<(usize, usize)> = None;
                while ti < text.len() {
                    let c = first(ti);
                    match p.get(pi) {
                        Some(LikeToken::One) => {
                            ti += c.len_utf8();
                            pi += 1;
                        }
                        Some(LikeToken::Char(x)) if *x == c => {
                            ti += c.len_utf8();
                            pi += 1;
                        }
                        Some(LikeToken::Any) => {
                            star = Some((pi, ti));
                            pi += 1;
                        }
                        _ => match star {
                            Some((sp, st)) => {
                                let next = st + first(st).len_utf8();
                                star = Some((sp, next));
                                ti = next;
                                pi = sp + 1;
                            }
                            None => return false,
                        },
                    }
                }
                p[pi..].iter().all(|t| *t == LikeToken::Any)
            }
        }
    }
}

/// A `LIKE` / `NOT LIKE` predicate pushed into a columnar scan so the scan can test stored
/// column bytes directly without materializing strings for non-matching rows.
///
/// SQL three-valued logic: `Value::Null` never matches, whether `negated` is `false` or `true`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextFilter {
    /// Filtered column (of the table).
    pub column: ColumnId,
    /// Original SQL pattern string (for plan display).
    pub pattern_text: String,
    /// Compiled pattern.
    pub pattern: LikePattern,
    /// `false` for `LIKE`, `true` for `NOT LIKE`.
    pub negated: bool,
}

impl TextFilter {
    /// Builds a `LIKE` (or `NOT LIKE` when `negated`) filter on `column`.
    pub fn like(column: ColumnId, pattern: &str, negated: bool) -> Self {
        Self {
            column,
            pattern_text: pattern.to_owned(),
            pattern: LikePattern::new(pattern),
            negated,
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
        self.pattern.matches(s) ^ self.negated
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

/// Finds the first occurrence of non-empty `needle` in `haystack` using 8-byte SWAR screening
/// on the first (and last, when `needle.len() >= 2`) byte.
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
            if mid.is_empty() || haystack[at + 1..at + last_off] == *mid {
                return Some(at);
            }
            hits &= hits - 1;
        }
        i += 8;
    }
    while i <= limit {
        if haystack[i] == first
            && haystack[i + last_off] == last
            && (mid.is_empty() || haystack[i + 1..i + last_off] == *mid)
        {
            return Some(i);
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
}
