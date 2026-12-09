//! FTS text normalization, Latin diacritics folding, stemming, and edit-distance-1 matching.

use super::bulk::hash_term32;

/// Maximum byte length of a single normalized FTS token (guarantees all terms fit comfortably
/// inside the on-disk `u16` length fields of `.fts` dictionary blocks and sparse indexes).
pub(super) const MAX_TOKEN_BYTES: usize = 1024;

#[inline]
fn truncate_token(buf: &mut String, start: usize) {
    let max_end = start.saturating_add(MAX_TOKEN_BYTES);
    if buf.len() > max_end {
        let mut end = max_end;
        while end > start && !buf.is_char_boundary(end) {
            end -= 1;
        }
        buf.truncate(end);
    }
}

/// Folds common Latin characters with diacritics to their ASCII base (lowercased).
#[inline]
fn fold_char(c: char) -> Option<char> {
    if c.is_ascii_alphanumeric() {
        return Some(c.to_ascii_lowercase());
    }
    let folded = match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å'
        | 'Ā' | 'Ă' | 'Ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => 'c',
        'ď' | 'đ' | 'Ď' | 'Đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ'
        | 'Ė' | 'Ę' | 'Ě' => 'e',
        'ğ' | 'ĝ' | 'ġ' | 'ģ' | 'Ğ' | 'Ĝ' | 'Ġ' | 'Ģ' => 'g',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī'
        | 'Ĭ' | 'Į' => 'i',
        'ĺ' | 'ļ' | 'ľ' | 'ł' | 'Ĺ' | 'Ļ' | 'Ľ' | 'Ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'Ñ' | 'Ń' | 'Ņ' | 'Ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø'
        | 'Ō' | 'Ŏ' | 'Ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' | 'Ŕ' | 'Ŗ' | 'Ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ß' | 'Ś' | 'Ŝ' | 'Ş' | 'Š' => 's',
        'ţ' | 'ť' | 'ŧ' | 'Ţ' | 'Ť' | 'Ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ'
        | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => 'u',
        'ý' | 'ÿ' | 'ŷ' | 'Ý' | 'Ÿ' | 'Ŷ' => 'y',
        'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => 'z',
        _ => return None,
    };
    Some(folded)
}

/// Normalizes and tokenizes text for indexing or querying.
///
/// - Lowercases ASCII and folds common Latin diacritics (`á→a`, `č→c`, `ř→r`, `ü→u`, …).
/// - Splits on whitespace and punctuation.
/// - For hyphenated compounds (e.g. `"Wi-Fi"`, `"USB-C"`, `"2-in-1"`):
///   - When `emit_parts` is `true` (indexing), emits BOTH the individual parts (`"wi"`, `"fi"`)
///     AND the joined compound (`"wifi"`, `"usbc"`).
///   - When `emit_parts` is `false` (querying), emits the joined compound (`"wifi"`, `"usbc"`)
///     so `"Wi-Fi 7"` and `"wifi 7"` produce the exact same query tokens `["wifi", "7"]`.
pub fn tokenize(text: &str, emit_parts: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut compound = String::new();
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();

    let flush = |out: &mut Vec<String>,
                 compound: &mut String,
                 parts: &mut Vec<String>,
                 cur: &mut String| {
        if !cur.is_empty() {
            parts.push(std::mem::take(cur));
        }
        if parts.is_empty() {
            compound.clear();
            return;
        }
        if parts.len() == 1 {
            out.push(parts.pop().unwrap_or_default());
        } else {
            if emit_parts {
                for p in parts.drain(..) {
                    out.push(p);
                }
            } else {
                parts.clear();
            }
            if !compound.is_empty() {
                out.push(std::mem::take(compound));
            }
        }
        compound.clear();
    };

    for ch in text.chars() {
        if let Some(fc) = fold_char(ch) {
            cur.push(fc);
            compound.push(fc);
        } else if ch == '-' || ch == '–' || ch == '—' {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
        } else {
            flush(&mut out, &mut compound, &mut parts, &mut cur);
        }
    }
    flush(&mut out, &mut compound, &mut parts, &mut cur);
    for t in &mut out {
        truncate_token(t, 0);
        stem(t);
    }
    out
}

/// Tokenizes a search query identically to [`tokenize`] with `emit_parts = false`, while also
/// recording whether each normalized token was explicitly suffixed with `'*'` (e.g. `"pro*"`).
pub(super) fn tokenize_query(text: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut compound = String::new();
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();

    let flush = |out: &mut Vec<(String, bool)>,
                 compound: &mut String,
                 parts: &mut Vec<String>,
                 cur: &mut String,
                 explicit_prefix: bool| {
        if !cur.is_empty() {
            parts.push(std::mem::take(cur));
        }
        if parts.is_empty() {
            compound.clear();
            return;
        }
        if parts.len() == 1 {
            out.push((parts.pop().unwrap_or_default(), explicit_prefix));
        } else {
            parts.clear();
            if !compound.is_empty() {
                out.push((std::mem::take(compound), explicit_prefix));
            }
        }
        compound.clear();
    };

    for ch in text.chars() {
        if let Some(fc) = fold_char(ch) {
            cur.push(fc);
            compound.push(fc);
        } else if ch == '-' || ch == '–' || ch == '—' {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
        } else {
            flush(&mut out, &mut compound, &mut parts, &mut cur, ch == '*');
        }
    }
    flush(&mut out, &mut compound, &mut parts, &mut cur, false);
    for (t, _) in &mut out {
        truncate_token(t, 0);
        stem(t);
    }
    out
}

/// A light English plural stemmer (after Harman's S-stemmer), applied to every token
/// at indexing and at query time, so `"laptops"` finds `"laptop"` and `"batteries"` finds
/// `"battery"`. Only alphabetic tokens of at least 4 letters change (`"ssds"` → `"ssd"`; model
/// numbers, units and `"gps"` stay):
///
/// - `-ies` → `-y`, except `-eies` and `-aies`;
/// - `-sses`, `-xes`, `-zes`, `-ches`, `-shes` → drop `-es` (`"classes"`, `"boxes"`,
///   `"switches"`);
/// - `-s` → drop, except `-ss`, `-us` and `-is` (`"glass"`, `"bus"`, `"axis"` stay).
///
/// The same word always stems the same way, so an index and its queries agree; a query token is
/// also expanded by prefix, so a partly typed word still finds the stemmed term.
pub fn stem(t: &mut String) {
    stem_tail(t, 0);
}

fn stem_tail(buf: &mut String, start: usize) {
    let slice = &buf[start..];
    if slice.len() < 4 || !slice.bytes().all(|b| b.is_ascii_lowercase()) {
        return;
    }
    if slice.ends_with("ies") && !slice.ends_with("eies") && !slice.ends_with("aies") {
        buf.truncate(buf.len() - 3);
        buf.push('y');
    } else if ["sses", "xes", "zes", "ches", "shes"]
        .iter()
        .any(|e| slice.ends_with(e))
    {
        buf.truncate(buf.len() - 2);
    } else if slice.ends_with('s')
        && !(slice.ends_with("ss") || slice.ends_with("us") || slice.ends_with("is"))
    {
        buf.truncate(buf.len() - 1);
    }
}

/// Returns `true` if `a` and `b` are within Damerau-Levenshtein distance ≤ 1
/// (1 insertion, 1 deletion, 1 substitution, or 1 adjacent transposition).
///
/// Operates directly on ASCII bytes (all normalized tokens are ASCII).
pub fn within_edit_distance_one(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let la = ab.len();
    let lb = bb.len();
    if la.abs_diff(lb) > 1 {
        return false;
    }
    if la == lb {
        let mut diff1 = None;
        let mut diff2 = None;
        for i in 0..la {
            if ab[i] != bb[i] {
                if diff1.is_none() {
                    diff1 = Some(i);
                } else if diff2.is_none() {
                    diff2 = Some(i);
                } else {
                    return false;
                }
            }
        }
        match (diff1, diff2) {
            (None, None) | (Some(_), None) => true,
            (Some(i), Some(j)) => j == i + 1 && ab[i] == bb[j] && ab[j] == bb[i],
            (None, Some(_)) => unreachable!(),
        }
    } else {
        // Ensure `short` is 1 byte shorter than `long`.
        let (short, long) = if la < lb { (ab, bb) } else { (bb, ab) };
        let (mut i, mut j) = (0, 0);
        let mut skipped = false;
        while i < short.len() && j < long.len() {
            if short[i] == long[j] {
                i += 1;
                j += 1;
            } else if !skipped {
                skipped = true;
                j += 1;
            } else {
                return false;
            }
        }
        true
    }
}

/// Reusable tokenization scratch buffers so bulk indexing performs zero heap allocations per
/// document.
#[derive(Default)]
pub(super) struct TokenizeScratch {
    pub(super) tok_buf: String,
    compound: String,
    parts_buf: String,
    part_ranges: Vec<(usize, usize)>,
    /// `(hash32, start, end, is_title)` spans into `tok_buf`.
    pub(super) doc_tokens: Vec<(u32, u32, u32, bool)>,
}

impl TokenizeScratch {
    pub(super) fn clear(&mut self) {
        self.tok_buf.clear();
        self.doc_tokens.clear();
    }

    #[inline]
    fn push_stemmed(&mut self, start: usize, is_title: bool) {
        truncate_token(&mut self.tok_buf, start);
        stem_tail(&mut self.tok_buf, start);
        let end = self.tok_buf.len();
        let h = hash_term32(&self.tok_buf.as_bytes()[start..end]);
        self.doc_tokens
            .push((h, start as u32, end as u32, is_title));
    }

    fn flush_word(&mut self, cur_start: &mut usize, is_title: bool) {
        if self.parts_buf.len() > *cur_start {
            self.part_ranges.push((*cur_start, self.parts_buf.len()));
        }
        if self.part_ranges.is_empty() {
            self.compound.clear();
            self.parts_buf.clear();
            *cur_start = 0;
            return;
        }
        if self.part_ranges.len() == 1 {
            let (a, b) = self.part_ranges[0];
            let start = self.tok_buf.len();
            self.tok_buf.push_str(&self.parts_buf[a..b]);
            self.push_stemmed(start, is_title);
        } else {
            for idx in 0..self.part_ranges.len() {
                let (a, b) = self.part_ranges[idx];
                let start = self.tok_buf.len();
                self.tok_buf.push_str(&self.parts_buf[a..b]);
                self.push_stemmed(start, is_title);
            }
            if !self.compound.is_empty() {
                let start = self.tok_buf.len();
                self.tok_buf.push_str(&self.compound);
                self.push_stemmed(start, is_title);
            }
        }
        self.compound.clear();
        self.parts_buf.clear();
        self.part_ranges.clear();
        *cur_start = 0;
    }

    /// Tokenizes `text` identically to [`tokenize`] with `emit_parts = true`, appending
    /// `(hash32, start, end, is_title)` spans into `self.doc_tokens` over `self.tok_buf`.
    pub(super) fn tokenize_field(&mut self, text: &str, is_title: bool) {
        self.compound.clear();
        self.parts_buf.clear();
        self.part_ranges.clear();
        let mut cur_start = 0usize;

        if text.is_ascii() {
            for &b in text.as_bytes() {
                if b.is_ascii_alphanumeric() {
                    let fc = b.to_ascii_lowercase() as char;
                    self.parts_buf.push(fc);
                    self.compound.push(fc);
                } else if b == b'-' {
                    if self.parts_buf.len() > cur_start {
                        self.part_ranges.push((cur_start, self.parts_buf.len()));
                        cur_start = self.parts_buf.len();
                    }
                } else if !self.parts_buf.is_empty() || !self.part_ranges.is_empty() {
                    self.flush_word(&mut cur_start, is_title);
                }
            }
        } else {
            for ch in text.chars() {
                if let Some(fc) = fold_char(ch) {
                    self.parts_buf.push(fc);
                    self.compound.push(fc);
                } else if ch == '-' || ch == '–' || ch == '—' {
                    if self.parts_buf.len() > cur_start {
                        self.part_ranges.push((cur_start, self.parts_buf.len()));
                        cur_start = self.parts_buf.len();
                    }
                } else if !self.parts_buf.is_empty() || !self.part_ranges.is_empty() {
                    self.flush_word(&mut cur_start, is_title);
                }
            }
        }
        if !self.parts_buf.is_empty() || !self.part_ranges.is_empty() {
            self.flush_word(&mut cur_start, is_title);
        }
    }
}
