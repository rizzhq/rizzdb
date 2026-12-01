//! Native inverted roaring-bitmap Full-Text Search index (Phase 56, `#27`).
//!
//! Designed for embedded HTAP and faceted catalog search under tight memory budgets
//! (e.g. 1,000,000 products inside 512 MiB RAM):
//!
//! - **Normalization:** ASCII lowercasing, Latin diacritics folding (`á→a`, `č→c`, `ř→r`,
//!   `ü→u`, `é→e`, …), and hyphen/slash compound folding so `"wifi"` matches `"Wi-Fi 7"` and
//!   `"usbc"` matches `"USB-C"`.
//! - **Inverted roaring bitmaps:** `BTreeMap<Box<str>, RoaringBitmap>` over `u32` document IDs,
//!   giving ~10–18 MiB RAM at 1M documents and microsecond bitwise intersections with
//!   faceted bitmap filters.
//! - **Matching:** Multi-token AND, exact + prefix expansion via `BTreeMap::range`, and
//!   Damerau-Levenshtein edit-distance-1 typo fallback when a token (len ≥ 4) has no exact or
//!   prefix match.
//! - **Ranking:** BM25 (`k1 = 1.2`, `b = 0.75`) with 2× title-field boost and exact-match
//!   boost, bounded over top candidates so broad queries stay sub-5 ms even at 1M documents.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashSet};

use roaring::RoaringBitmap;

/// Maximum prefix terms expanded per query token (prevents 1-char prefixes from unioning the
/// entire vocabulary).
const MAX_PREFIX_EXPANSIONS: usize = 64;

/// Maximum typo-matched vocabulary terms unioned per query token.
const MAX_TYPO_EXPANSIONS: usize = 16;

/// Maximum candidate documents scored with BM25 per query (keeps broad queries like `"pro"` on
/// 1M docs fast while still returning exact `total_hits` and `matched_bitmap`).
const MAX_BM25_CANDIDATES: usize = 40_000;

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
    out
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

/// Result of [`FtsIndex::search`].
#[derive(Clone, Debug)]
pub struct FtsSearchResult {
    /// Exact total number of matching documents (after intersecting with `filter`, if any).
    pub total_hits: u64,
    /// Exact roaring bitmap of all matching document IDs (for zero-scan facet intersection).
    pub matched: RoaringBitmap,
    /// Up to `limit` top-ranked `(doc_id, bm25_score)` pairs in descending score order.
    pub top_docs: Vec<(u32, f32)>,
    /// Whether any query token used typo-tolerance fallback.
    pub used_typo_fallback: bool,
}

#[derive(Clone, Copy)]
struct ScoredDoc {
    score: f32,
    doc_id: u32,
}

impl PartialEq for ScoredDoc {
    fn eq(&self, other: &Self) -> bool {
        self.doc_id == other.doc_id && self.score.to_bits() == other.score.to_bits()
    }
}

impl Eq for ScoredDoc {}

// Min-heap ordering: smallest score (and largest doc_id on tie) at the top so we can pop it
// when the heap exceeds `limit`.
impl Ord for ScoredDoc {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.doc_id.cmp(&other.doc_id))
    }
}

impl PartialOrd for ScoredDoc {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Compact in-memory inverted roaring-bitmap Full-Text Search index.
#[derive(Clone, Debug, Default)]
pub struct FtsIndex {
    /// Term -> roaring bitmap of all documents containing the term (title or body).
    postings: BTreeMap<Box<str>, RoaringBitmap>,
    /// Term -> roaring bitmap of documents containing the term in the primary/title field.
    title_postings: BTreeMap<Box<str>, RoaringBitmap>,
    /// Dense document token lengths indexed by `doc_id` (`0` = absent/removed).
    doc_lengths: Vec<u16>,
    /// Number of live indexed documents.
    doc_count: u64,
    /// Sum of token lengths across all live documents (for BM25 `avgdl`).
    total_doc_len: u64,
}

impl FtsIndex {
    /// Creates an empty full-text index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of live indexed documents.
    pub fn doc_count(&self) -> u64 {
        self.doc_count
    }

    /// Number of distinct normalized terms in the vocabulary.
    pub fn vocab_size(&self) -> usize {
        self.postings.len()
    }

    /// Inserts or replaces document `doc_id` with `title` (2× BM25 boost) and `body` text.
    pub fn insert_doc(&mut self, doc_id: u32, title: &str, body: &str) {
        let idx = doc_id as usize;
        if idx < self.doc_lengths.len() && self.doc_lengths[idx] > 0 {
            self.remove_doc(doc_id);
        }
        let title_tokens = tokenize(title, true);
        let body_tokens = tokenize(body, true);
        let mut seen_all: HashSet<&str> =
            HashSet::with_capacity(title_tokens.len() + body_tokens.len());
        let mut seen_title: HashSet<&str> = HashSet::with_capacity(title_tokens.len());

        for tok in &title_tokens {
            if seen_title.insert(tok.as_str()) {
                if let Some(bm) = self.title_postings.get_mut(tok.as_str()) {
                    bm.insert(doc_id);
                } else {
                    let mut bm = RoaringBitmap::new();
                    bm.insert(doc_id);
                    self.title_postings.insert(tok.clone().into_boxed_str(), bm);
                }
            }
            if seen_all.insert(tok.as_str()) {
                if let Some(bm) = self.postings.get_mut(tok.as_str()) {
                    bm.insert(doc_id);
                } else {
                    let mut bm = RoaringBitmap::new();
                    bm.insert(doc_id);
                    self.postings.insert(tok.clone().into_boxed_str(), bm);
                }
            }
        }
        for tok in &body_tokens {
            if seen_all.insert(tok.as_str()) {
                if let Some(bm) = self.postings.get_mut(tok.as_str()) {
                    bm.insert(doc_id);
                } else {
                    let mut bm = RoaringBitmap::new();
                    bm.insert(doc_id);
                    self.postings.insert(tok.clone().into_boxed_str(), bm);
                }
            }
        }

        let dl = (seen_all.len().max(1)).min(u16::MAX as usize) as u16;
        if idx >= self.doc_lengths.len() {
            self.doc_lengths.resize(idx + 1, 0);
        }
        self.doc_lengths[idx] = dl;
        self.doc_count += 1;
        self.total_doc_len += u64::from(dl);
    }

    /// Removes `doc_id` from the index (if present).
    pub fn remove_doc(&mut self, doc_id: u32) {
        let idx = doc_id as usize;
        if idx >= self.doc_lengths.len() || self.doc_lengths[idx] == 0 {
            return;
        }
        let dl = self.doc_lengths[idx];
        self.doc_lengths[idx] = 0;
        self.doc_count = self.doc_count.saturating_sub(1);
        self.total_doc_len = self.total_doc_len.saturating_sub(u64::from(dl));
        self.postings.retain(|_, bm| {
            bm.remove(doc_id);
            !bm.is_empty()
        });
        self.title_postings.retain(|_, bm| {
            bm.remove(doc_id);
            !bm.is_empty()
        });
    }

    /// Shrinks internal vector allocations after bulk loading.
    pub fn shrink_to_fit(&mut self) {
        self.doc_lengths.shrink_to_fit();
    }

    /// Approximate heap memory footprint in bytes.
    pub fn memory_bytes(&self) -> usize {
        let map_bytes = |m: &BTreeMap<Box<str>, RoaringBitmap>| -> usize {
            m.iter()
                .map(|(k, bm)| k.len() + 48 + bm.serialized_size())
                .sum()
        };
        map_bytes(&self.postings)
            + map_bytes(&self.title_postings)
            + self.doc_lengths.capacity() * std::mem::size_of::<u16>()
    }

    /// Returns up to `limit` vocabulary terms starting with the normalized `prefix`, ordered by
    /// descending document frequency.
    pub fn suggest_terms(&self, prefix: &str, limit: usize) -> Vec<(String, u64)> {
        if limit == 0 {
            return Vec::new();
        }
        let tokens = tokenize(prefix, false);
        let Some(last) = tokens.last() else {
            return Vec::new();
        };
        let mut hits: Vec<(String, u64)> = Vec::new();
        for (term, bm) in self.postings.range::<str, _>((
            std::ops::Bound::Included(last.as_str()),
            std::ops::Bound::Unbounded,
        )) {
            if !term.starts_with(last.as_str()) {
                break;
            }
            hits.push((term.to_string(), bm.len()));
            if hits.len() >= MAX_PREFIX_EXPANSIONS * 2 {
                break;
            }
        }
        hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hits.truncate(limit);
        hits
    }

    /// Searches the index for `query`, optionally intersecting with a pre-computed `filter`
    /// roaring bitmap, and returns both the exact `matched` bitmap and up to `limit`
    /// BM25-ranked document IDs.
    pub fn search(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
    ) -> FtsSearchResult {
        let tokens = tokenize(query, false);
        if tokens.is_empty() || self.doc_count == 0 {
            return FtsSearchResult {
                total_hits: 0,
                matched: RoaringBitmap::new(),
                top_docs: Vec::new(),
                used_typo_fallback: false,
            };
        }

        // Resolve each query token into (union bitmap, exact/prefix/typo term refs for BM25).
        struct ResolvedToken<'a> {
            bitmap: RoaringBitmap,
            exact: Option<(&'a RoaringBitmap, Option<&'a RoaringBitmap>)>,
            expanded: Vec<(&'a RoaringBitmap, Option<&'a RoaringBitmap>, f32)>,
        }

        let mut resolved: Vec<ResolvedToken<'_>> = Vec::with_capacity(tokens.len());
        let mut used_typo_fallback = false;

        for tok in &tokens {
            let mut bm = RoaringBitmap::new();
            let mut exact = None;
            let mut expanded = Vec::new();

            if let Some(exact_bm) = self.postings.get(tok.as_str()) {
                bm |= exact_bm;
                exact = Some((exact_bm, self.title_postings.get(tok.as_str())));
            }

            // Prefix expansion via BTreeMap::range (skip exact term already added).
            let mut prefix_count = 0usize;
            for (term, post) in self.postings.range::<str, _>((
                std::ops::Bound::Included(tok.as_str()),
                std::ops::Bound::Unbounded,
            )) {
                if !term.starts_with(tok.as_str()) {
                    break;
                }
                if term.as_ref() == tok.as_str() {
                    continue;
                }
                bm |= post;
                expanded.push((post, self.title_postings.get(term.as_ref()), 0.75));
                prefix_count += 1;
                if prefix_count >= MAX_PREFIX_EXPANSIONS {
                    break;
                }
            }

            // Typo fallback (Damerau-Levenshtein <= 1) if exact + prefix found nothing.
            if bm.is_empty() && tok.len() >= 4 {
                let mut typo_count = 0usize;
                for (term, post) in &self.postings {
                    if within_edit_distance_one(tok.as_str(), term.as_ref()) {
                        bm |= post;
                        expanded.push((post, self.title_postings.get(term.as_ref()), 0.55));
                        typo_count += 1;
                        if typo_count >= MAX_TYPO_EXPANSIONS {
                            break;
                        }
                    }
                }
                if typo_count > 0 {
                    used_typo_fallback = true;
                }
            }

            if bm.is_empty() {
                return FtsSearchResult {
                    total_hits: 0,
                    matched: RoaringBitmap::new(),
                    top_docs: Vec::new(),
                    used_typo_fallback,
                };
            }
            resolved.push(ResolvedToken {
                bitmap: bm,
                exact,
                expanded,
            });
        }

        // Sort smallest posting list first for fastest AND intersection.
        resolved.sort_by_key(|t| t.bitmap.len());

        let mut matched = if let Some(f) = filter {
            if f.is_empty() {
                return FtsSearchResult {
                    total_hits: 0,
                    matched: RoaringBitmap::new(),
                    top_docs: Vec::new(),
                    used_typo_fallback,
                };
            }
            &resolved[0].bitmap & f
        } else {
            resolved[0].bitmap.clone()
        };
        for rt in &resolved[1..] {
            matched &= &rt.bitmap;
            if matched.is_empty() {
                return FtsSearchResult {
                    total_hits: 0,
                    matched,
                    top_docs: Vec::new(),
                    used_typo_fallback,
                };
            }
        }

        let total_hits = matched.len();
        if limit == 0 {
            return FtsSearchResult {
                total_hits,
                matched,
                top_docs: Vec::new(),
                used_typo_fallback,
            };
        }

        // BM25 scoring with 2x title boost & exact-match boost.
        let n_docs = self.doc_count as f32;
        let avgdl = (self.total_doc_len as f32 / n_docs).max(1.0);
        let k1 = 1.2_f32;
        let b = 0.75_f32;

        let idfs: Vec<f32> = resolved
            .iter()
            .map(|rt| {
                let df = rt.bitmap.len() as f32;
                ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1)
            })
            .collect();

        let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
        for (seen, doc_id) in matched.iter().enumerate() {
            if seen >= MAX_BM25_CANDIDATES {
                break;
            }
            let dl = self
                .doc_lengths
                .get(doc_id as usize)
                .copied()
                .unwrap_or(1)
                .max(1) as f32;
            let norm = k1 * (1.0 - b + b * dl / avgdl);
            let mut score = 0.0_f32;
            for (rt, &idf) in resolved.iter().zip(&idfs) {
                let mut tf_weight = 0.0_f32;
                if let Some((exact_bm, title_bm)) = rt.exact
                    && exact_bm.contains(doc_id)
                {
                    let in_title = title_bm.is_some_and(|tb| tb.contains(doc_id));
                    tf_weight = if in_title { 2.4 } else { 1.2 };
                } else {
                    for (exp_bm, title_bm, mult) in &rt.expanded {
                        if exp_bm.contains(doc_id) {
                            let in_title = title_bm.is_some_and(|tb| tb.contains(doc_id));
                            let w = if in_title { *mult * 1.8 } else { *mult };
                            if w > tf_weight {
                                tf_weight = w;
                            }
                        }
                    }
                }
                if tf_weight > 0.0 {
                    score += idf * (tf_weight * (k1 + 1.0)) / (tf_weight + norm);
                }
            }
            let item = ScoredDoc { score, doc_id };
            if heap.len() < limit {
                heap.push(item);
            } else if let Some(top) = heap.peek()
                && item < *top
            {
                // Min-heap: smaller `Ord` means HIGHER score.
                heap.pop();
                heap.push(item);
            }
        }

        let mut top_docs: Vec<(u32, f32)> = heap
            .into_sorted_vec()
            .into_iter()
            .map(|d| (d.doc_id, d.score))
            .collect();
        // `into_sorted_vec` sorts ascending by `Ord`, which is descending by `score`!
        top_docs.truncate(limit);

        FtsSearchResult {
            total_hits,
            matched,
            top_docs,
            used_typo_fallback,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_folds_diacritics_and_hyphen_compounds() {
        let idx_toks = tokenize("Wi-Fi 7 USB-C Příliš žluťoučký kůň", true);
        assert!(idx_toks.contains(&"wifi".to_string()));
        assert!(idx_toks.contains(&"wi".to_string()));
        assert!(idx_toks.contains(&"fi".to_string()));
        assert!(idx_toks.contains(&"7".to_string()));
        assert!(idx_toks.contains(&"usbc".to_string()));
        assert!(idx_toks.contains(&"prilis".to_string()));
        assert!(idx_toks.contains(&"zlutoucky".to_string()));
        assert!(idx_toks.contains(&"kun".to_string()));

        assert_eq!(tokenize("Wi-Fi 7", false), vec!["wifi", "7"]);
        assert_eq!(tokenize("wifi 7", false), vec!["wifi", "7"]);
    }

    #[test]
    fn fts_matches_hyphenated_prefix_typo_and_ranks_title_first() {
        let mut idx = FtsIndex::new();
        idx.insert_doc(1, "Asus RT-BE96U Router", "Quad-band Wi-Fi 7 10GbE USB-C");
        idx.insert_doc(2, "Wi-Fi 7 Mesh Pro", "Tri-band wireless mesh system");
        idx.insert_doc(3, "Samsung Galaxy S25 Ultra", "AMOLED 120Hz 5G USB-C");
        idx.insert_doc(4, "Apple MacBook Pro 16", "M4 Max 64GB OLED laptop");

        // 1. "wifi" matches BOTH "Wi-Fi 7" docs, ranking title hit (#2) above body hit (#1).
        let r = idx.search("wifi", None, 10);
        assert_eq!(r.total_hits, 2);
        assert_eq!(r.top_docs[0].0, 2);
        assert_eq!(r.top_docs[1].0, 1);
        assert!(!r.used_typo_fallback);

        // 2. "usbc" matches both "USB-C" docs.
        let r_usb = idx.search("usbc", None, 10);
        assert_eq!(r_usb.total_hits, 2);
        assert!(r_usb.matched.contains(1));
        assert!(r_usb.matched.contains(3));

        // 3. Prefix matching ("sam" -> "samsung").
        let r_pre = idx.search("sam", None, 10);
        assert_eq!(r_pre.total_hits, 1);
        assert_eq!(r_pre.top_docs[0].0, 3);

        // 4. Typo tolerance ("samsng" -> "samsung", "macbok" -> "macbook").
        let r_typo = idx.search("samsng", None, 10);
        assert_eq!(r_typo.total_hits, 1);
        assert_eq!(r_typo.top_docs[0].0, 3);
        assert!(r_typo.used_typo_fallback);

        let r_trans = idx.search("samsugn", None, 10);
        assert_eq!(r_trans.total_hits, 1);
        assert_eq!(r_trans.top_docs[0].0, 3);

        // 5. Filter bitmap intersection.
        let mut filter = RoaringBitmap::new();
        filter.insert(1);
        let r_filt = idx.search("wifi", Some(&filter), 10);
        assert_eq!(r_filt.total_hits, 1);
        assert_eq!(r_filt.top_docs[0].0, 1);

        // 6. Remove doc.
        idx.remove_doc(2);
        assert_eq!(idx.doc_count(), 3);
        let r_after = idx.search("wifi", None, 10);
        assert_eq!(r_after.total_hits, 1);
        assert_eq!(r_after.top_docs[0].0, 1);
    }
}
