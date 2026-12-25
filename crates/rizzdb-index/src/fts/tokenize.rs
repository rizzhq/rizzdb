//! FTS text normalization, Latin diacritics folding, Unicode script preservation, stemming,
//! and Damerau-Levenshtein edit-distance-1 matching.

use super::hash_term32;

/// Maximum byte length of a single normalized FTS token (guarantees all terms fit comfortably
/// inside the on-disk `u16` length fields of full-text `.seg` dictionary blocks and sparse indexes).
pub(crate) const MAX_TOKEN_BYTES: usize = 1024;

/// English nouns ending in `-ies` whose singular and plural share the same `-ies` form (must not
/// be stemmed to `-y` or `-ie`).
const INVARIANT_IES: &[&str] = &[
    "caries",
    "docuseries",
    "facies",
    "miniseries",
    "rabies",
    "scabies",
    "series",
    "species",
    "subspecies",
    "timeseries",
];

/// Sorted English `-ie` + `s` plurals whose singular ends in `-ie` rather than `-y` (e.g.
/// `"movies"` → `"movie"`, `"cookies"` → `"cookie"`). Binary-searched in O(log n) only for tokens
/// ending in `"ies"`.
const IE_PLURALS: &[&str] = &[
    "aunties",
    "baddies",
    "barbies",
    "beanies",
    "besties",
    "birdies",
    "bogies",
    "boogies",
    "bookies",
    "bougies",
    "brasseries",
    "brownies",
    "caddies",
    "calories",
    "camaraderies",
    "charcuteries",
    "collies",
    "cookies",
    "curies",
    "cuties",
    "eeries",
    "foodies",
    "freebies",
    "genies",
    "goalies",
    "goodies",
    "groupies",
    "hippies",
    "hoodies",
    "indies",
    "junkies",
    "kiddies",
    "lingeries",
    "meanies",
    "menageries",
    "movies",
    "neckties",
    "newbies",
    "oldies",
    "onesies",
    "patisseries",
    "pinkies",
    "pixies",
    "prairies",
    "quickies",
    "reveries",
    "rookies",
    "rotisseries",
    "selfies",
    "sharpies",
    "smoothies",
    "softies",
    "sorties",
    "sweeties",
    "talkies",
    "techies",
    "toughies",
    "undies",
    "valkyries",
    "veggies",
    "walkies",
    "yuppies",
    "zombies",
];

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

/// Folds ASCII alphanumerics and common Latin diacritics (including Turkish `'ı'` and `'İ'`)
/// to their lowercase ASCII base.
#[inline]
fn fold_latin_char(c: char) -> Option<char> {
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
        | 'Ĭ' | 'Į' | 'İ' => 'i',
        'ĺ' | 'ļ' | 'ľ' | 'ł' | 'Ĺ' | 'Ļ' | 'Ľ' | 'Ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'Ñ' | 'Ń' | 'Ņ' | 'Ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø'
        | 'Ō' | 'Ŏ' | 'Ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' | 'Ŕ' | 'Ŗ' | 'Ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ß' | 'ẞ' | 'Ś' | 'Ŝ' | 'Ş' | 'Š' => 's',
        'ţ' | 'ť' | 'ŧ' | 'Ţ' | 'Ť' | 'Ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ'
        | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => 'u',
        'ý' | 'ÿ' | 'ŷ' | 'Ý' | 'Ÿ' | 'Ŷ' => 'y',
        'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => 'z',
        _ => return None,
    };
    Some(folded)
}

enum FoldAction {
    /// Character appended to the active token buffers.
    Token,
    /// Combining diacritical mark ignored inside an active token without breaking it.
    CombiningSkip,
    /// Hyphen/dash joining compound parts.
    Hyphen,
    /// Word separator.
    Separator,
}

#[inline]
fn fold_into(c: char, a: &mut String, b: &mut String) -> FoldAction {
    if let Some(fc) = fold_latin_char(c) {
        a.push(fc);
        b.push(fc);
        return FoldAction::Token;
    }
    if ('\u{0300}'..='\u{036F}').contains(&c) {
        return FoldAction::CombiningSkip;
    }
    if c == '-' || c == '–' || c == '—' {
        return FoldAction::Hyphen;
    }
    if c.is_alphanumeric() {
        for lc in c.to_lowercase() {
            if lc != '\u{0307}' {
                a.push(lc);
                b.push(lc);
            }
        }
        return FoldAction::Token;
    }
    FoldAction::Separator
}

/// Normalizes and tokenizes text for indexing or querying.
///
/// - Lowercases ASCII and folds common Latin diacritics (`á→a`, `č→c`, `ř→r`, `ü→u`, `İ→i`, `ı→i`, …).
/// - Preserves non-Latin Unicode alphanumeric scripts (Cyrillic, Greek, Arabic, Hebrew, Hangul,
///   whitespace-delimited CJK, …) in lowercased UTF-8 form.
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
        match fold_into(ch, &mut cur, &mut compound) {
            FoldAction::Token | FoldAction::CombiningSkip => {}
            FoldAction::Hyphen => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            FoldAction::Separator => {
                flush(&mut out, &mut compound, &mut parts, &mut cur);
            }
        }
    }
    flush(&mut out, &mut compound, &mut parts, &mut cur);
    for t in &mut out {
        truncate_token(t, 0);
        stem(t);
    }
    out
}

/// Position increment gap inserted between `title` and `body` fields so exact phrase queries
/// never match across the boundary from the end of `title` into the start of `body`.
pub(crate) const FIELD_POS_GAP: u32 = 100;

/// Parsed FTS search query with free tokens and exact-phrase clauses (`"term1 term2 ..."`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct ParsedQuery {
    /// Free tokens: `(normalized_term, explicit_prefix_star, exact_only)`.
    /// Single-term quoted strings like `"oled"` become `exact_only = true` (no prefix or typo
    /// fallback).
    pub(crate) free_tokens: Vec<(String, bool, bool)>,
    /// Multi-term exact phrase clauses (`len >= 2`), each normalized/stemmed identically to
    /// [`tokenize`] with `emit_parts = false`.
    pub(crate) phrases: Vec<Vec<String>>,
}

impl ParsedQuery {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.free_tokens.is_empty() && self.phrases.is_empty()
    }
}

/// Parses a search query into free tokens (supporting explicit `tok*` prefixes and single-token
/// `"exact"` quotes) and multi-token exact phrase clauses (`"term1 term2 ..."`).
///
/// Tokens with an explicit `'*'` prefix marker are NOT stemmed so prefix lookups like `"teles*"`,
/// `"series*"`, or `"movie*"` match the exact indexed prefix instead of an over-stemmed stem.
pub(crate) fn parse_query(text: &str) -> ParsedQuery {
    let mut parsed = ParsedQuery::default();
    let mut in_quote = false;
    let mut cur_phrase: Vec<String> = Vec::new();
    let mut compound = String::new();
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();

    let flush = |parsed: &mut ParsedQuery,
                 in_quote: bool,
                 cur_phrase: &mut Vec<String>,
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
        let mut tok = if parts.len() == 1 {
            parts.pop().unwrap_or_default()
        } else {
            parts.clear();
            std::mem::take(compound)
        };
        compound.clear();
        if tok.is_empty() {
            return;
        }
        truncate_token(&mut tok, 0);
        if in_quote {
            stem(&mut tok);
            cur_phrase.push(tok);
        } else {
            if !explicit_prefix {
                stem(&mut tok);
            }
            parsed.free_tokens.push((tok, explicit_prefix, false));
        }
    };

    let finish_phrase = |parsed: &mut ParsedQuery, cur_phrase: &mut Vec<String>| {
        if cur_phrase.len() == 1 {
            let only = cur_phrase.pop().expect("len == 1");
            parsed.free_tokens.push((only, false, true));
        } else if cur_phrase.len() >= 2 {
            parsed.phrases.push(std::mem::take(cur_phrase));
        }
    };

    for ch in text.chars() {
        if ch == '"' {
            flush(
                &mut parsed,
                in_quote,
                &mut cur_phrase,
                &mut compound,
                &mut parts,
                &mut cur,
                false,
            );
            if in_quote {
                finish_phrase(&mut parsed, &mut cur_phrase);
                in_quote = false;
            } else {
                in_quote = true;
            }
            continue;
        }
        match fold_into(ch, &mut cur, &mut compound) {
            FoldAction::Token | FoldAction::CombiningSkip => {}
            FoldAction::Hyphen => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            FoldAction::Separator => {
                flush(
                    &mut parsed,
                    in_quote,
                    &mut cur_phrase,
                    &mut compound,
                    &mut parts,
                    &mut cur,
                    !in_quote && ch == '*',
                );
            }
        }
    }
    flush(
        &mut parsed,
        in_quote,
        &mut cur_phrase,
        &mut compound,
        &mut parts,
        &mut cur,
        false,
    );
    if in_quote {
        finish_phrase(&mut parsed, &mut cur_phrase);
    }
    // Deduplicate query terms/phrases (preserving order) and cap expansion so repeated
    // adversarial query strings cannot blow up token resolution or WAND cursors.
    const MAX_QUERY_FREE_TOKENS: usize = 64;
    const MAX_QUERY_PHRASES: usize = 32;
    const MAX_PHRASE_TERMS: usize = 32;
    let mut seen_free: std::collections::HashSet<(String, bool, bool)> =
        std::collections::HashSet::with_capacity(
            parsed.free_tokens.len().min(MAX_QUERY_FREE_TOKENS),
        );
    parsed
        .free_tokens
        .retain(|t| seen_free.len() < MAX_QUERY_FREE_TOKENS && seen_free.insert(t.clone()));
    let mut seen_phrases: std::collections::HashSet<Vec<String>> =
        std::collections::HashSet::with_capacity(parsed.phrases.len().min(MAX_QUERY_PHRASES));
    for p in &mut parsed.phrases {
        p.truncate(MAX_PHRASE_TERMS);
    }
    parsed.phrases.retain(|p| {
        p.len() >= 2 && seen_phrases.len() < MAX_QUERY_PHRASES && seen_phrases.insert(p.clone())
    });
    parsed
}

/// A light English plural stemmer (after Harman's S-stemmer), applied to every non-prefix token
/// at indexing and at query time, so `"laptops"` finds `"laptop"`, `"movies"` finds `"movie"`,
/// and `"batteries"` finds `"battery"`. Only ASCII alphabetic tokens of at least 4 letters change
/// (`"ssds"` → `"ssd"`; model numbers, units, non-Latin scripts, and `"gps"` stay):
///
/// - invariant `-ies` nouns (`"series"`, `"species"`, …) stay unchanged;
/// - `-ie` + `s` plurals (4-letter `Cies` like `"ties"`/`"pies"` and common `-ie` words like
///   `"movies"`/`"cookies"`/`"hoodies"`) → drop `-s` (`"movie"`, `"cookie"`, `"hoodie"`);
/// - remaining `-ies` → `-y`, except `-eies` and `-aies` (`"batteries"` → `"battery"`);
/// - `-sses`, `-xes`, `-zes`, `-ches`, `-shes` → drop `-es` (`"classes"`, `"boxes"`,
///   `"switches"`);
/// - `-s` → drop, except `-ss`, `-us` and `-is` (`"glass"`, `"bus"`, `"axis"` stay).
pub fn stem(t: &mut String) {
    stem_tail(t, 0);
}

fn stem_tail(buf: &mut String, start: usize) {
    let slice = &buf[start..];
    if slice.len() < 4 || !slice.bytes().all(|b| b.is_ascii_lowercase()) {
        return;
    }
    if slice.ends_with("ies") && !slice.ends_with("eies") && !slice.ends_with("aies") {
        if INVARIANT_IES.binary_search(&slice).is_ok()
            || slice.ends_with("series")
            || slice.ends_with("species")
        {
            return;
        }
        if slice.len() == 4 || IE_PLURALS.binary_search(&slice).is_ok() {
            // `-ie` + `s` plural (e.g. `ties` -> `tie`, `movies` -> `movie`, `cookies` -> `cookie`).
            buf.truncate(buf.len() - 1);
        } else {
            buf.truncate(buf.len() - 3);
            buf.push('y');
        }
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
/// Uses a zero-allocation byte fast path for ASCII tokens and falls back to Unicode scalar
/// comparison for non-Latin tokens.
pub fn within_edit_distance_one(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return within_edit_distance_one_slice(a.as_bytes(), b.as_bytes());
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    within_edit_distance_one_slice(&ac, &bc)
}

#[inline]
fn within_edit_distance_one_slice<T: Eq>(ab: &[T], bb: &[T]) -> bool {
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
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub(crate) struct TokenizeScratch {
    pub(crate) tok_buf: String,
    compound: String,
    parts_buf: String,
    part_ranges: Vec<(usize, usize)>,
    /// `(hash32, start, end, pos, is_title)` spans into `tok_buf`.
    pub(crate) doc_tokens: Vec<(u32, u32, u32, u32, bool)>,
}

impl TokenizeScratch {
    pub(crate) fn clear(&mut self) {
        self.tok_buf.clear();
        self.doc_tokens.clear();
    }

    #[inline]
    fn push_stemmed(&mut self, start: usize, pos: u32, is_title: bool) {
        truncate_token(&mut self.tok_buf, start);
        stem_tail(&mut self.tok_buf, start);
        let end = self.tok_buf.len();
        let h = hash_term32(&self.tok_buf.as_bytes()[start..end]);
        self.doc_tokens
            .push((h, start as u32, end as u32, pos, is_title));
    }

    fn flush_word(
        &mut self,
        cur_start: &mut usize,
        word_slots: &mut u32,
        base_pos: u32,
        is_title: bool,
    ) {
        if self.parts_buf.len() > *cur_start {
            self.part_ranges.push((*cur_start, self.parts_buf.len()));
        }
        if self.part_ranges.is_empty() {
            self.compound.clear();
            self.parts_buf.clear();
            *cur_start = 0;
            return;
        }
        let pos = base_pos.saturating_add(*word_slots);
        *word_slots = word_slots.saturating_add(1);
        if self.part_ranges.len() == 1 {
            let (a, b) = self.part_ranges[0];
            let start = self.tok_buf.len();
            self.tok_buf.push_str(&self.parts_buf[a..b]);
            self.push_stemmed(start, pos, is_title);
        } else {
            for idx in 0..self.part_ranges.len() {
                let (a, b) = self.part_ranges[idx];
                let start = self.tok_buf.len();
                self.tok_buf.push_str(&self.parts_buf[a..b]);
                self.push_stemmed(start, pos, is_title);
            }
            if !self.compound.is_empty() {
                let start = self.tok_buf.len();
                self.tok_buf.push_str(&self.compound);
                self.push_stemmed(start, pos, is_title);
            }
        }
        self.compound.clear();
        self.parts_buf.clear();
        self.part_ranges.clear();
        *cur_start = 0;
    }

    /// Tokenizes `text` identically to [`tokenize`] with `emit_parts = true`, appending
    /// `(hash32, start, end, pos, is_title)` spans into `self.doc_tokens` over `self.tok_buf`
    /// starting at `base_pos`, and returns the number of word slots emitted.
    pub(crate) fn tokenize_field(&mut self, text: &str, is_title: bool, base_pos: u32) -> u32 {
        self.compound.clear();
        self.parts_buf.clear();
        self.part_ranges.clear();
        let mut cur_start = 0usize;
        let mut word_slots = 0u32;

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
                    self.flush_word(&mut cur_start, &mut word_slots, base_pos, is_title);
                }
            }
        } else {
            for ch in text.chars() {
                match fold_into(ch, &mut self.parts_buf, &mut self.compound) {
                    FoldAction::Token | FoldAction::CombiningSkip => {}
                    FoldAction::Hyphen => {
                        if self.parts_buf.len() > cur_start {
                            self.part_ranges.push((cur_start, self.parts_buf.len()));
                            cur_start = self.parts_buf.len();
                        }
                    }
                    FoldAction::Separator => {
                        if !self.parts_buf.is_empty() || !self.part_ranges.is_empty() {
                            self.flush_word(&mut cur_start, &mut word_slots, base_pos, is_title);
                        }
                    }
                }
            }
        }
        if !self.parts_buf.is_empty() || !self.part_ranges.is_empty() {
            self.flush_word(&mut cur_start, &mut word_slots, base_pos, is_title);
        }
        word_slots
    }
}
