//! Shared full-text tokenization, edit-distance automaton, pre-tokenized document deltas, and
//! varint primitives used by segmented full-text indexes (`segment::fulltext`, `ADR-0046`,
//! `ADR-0083`).

use std::sync::Arc as StdArc;

pub(crate) mod automaton;
pub(crate) mod tokenize;

pub use tokenize::{stem, tokenize, within_edit_distance_one};

use tokenize::{FIELD_POS_GAP, TokenizeScratch};

/// Immutable shared term key for in-memory FTS deltas and prepared documents.
/// Uses `std::sync::Arc` rather than the loom shim because term slices are immutable once created.
pub(crate) type TermKey = StdArc<str>;

/// Fast deterministic 32-bit hash with full avalanche (used by per-block 1024-bit Bloom filters).
#[inline]
pub(super) fn hash_term32(bytes: &[u8]) -> u32 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (bytes.len() as u64);
    let mut i = 0usize;
    while i + 8 <= bytes.len() {
        let word = u64::from_le_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ]);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        i += 8;
    }
    if i + 4 <= bytes.len() {
        let word = u64::from(u32::from_le_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
        ]));
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        i += 4;
    }
    while i < bytes.len() {
        h = (h.rotate_left(5) ^ u64::from(bytes[i])).wrapping_mul(K);
        i += 1;
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    (h ^ (h >> 32)) as u32
}

/// Encodes a `u32` as unsigned LEB128 varint.
#[inline]
pub(crate) fn encode_uvarint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Encodes a `u64` as unsigned LEB128 varint.
#[inline]
pub(crate) fn encode_uvarint64(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Decodes an unsigned LEB128 `u32` varint, returning `None` on truncation or overflow.
#[inline]
pub(crate) fn decode_uvarint(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let mut val = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let &b = buf.get(*pos)?;
        *pos += 1;
        let low = u32::from(b & 0x7f);
        if shift == 28 && low > 0x0f {
            return None;
        }
        val |= low << shift;
        if b & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

/// Decodes an unsigned LEB128 `u64` varint, returning `None` on truncation or overflow.
#[inline]
pub(crate) fn decode_uvarint64(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let &b = buf.get(*pos)?;
        *pos += 1;
        let low = u64::from(b & 0x7f);
        if shift == 63 && low > 1 {
            return None;
        }
        val |= low << shift;
        if b & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

/// Reusable scratch buffers for [`PreparedFtsDoc::from_text`] and
/// [`PreparedFtsDoc::doc_len_of_text`], amortizing tokenization allocations across batched
/// commits.
#[derive(Default)]
pub struct FtsInsertScratch {
    tok: TokenizeScratch,
}

/// One pre-tokenized term entry produced during commit preparation outside the global commit lock.
#[derive(Clone, Debug)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct PreparedFtsTerm {
    /// Normalized term key.
    pub term: TermKey,
    /// Sorted token positions across title and body.
    pub positions: Vec<u32>,
    /// Occurrences in the title field (`0` for body-only terms).
    pub tf_title: u16,
}

/// Pre-tokenized document delta ready to install into a segmented full-text index without
/// tokenizing under the global commit lock.
#[derive(Clone, Debug)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct PreparedFtsDoc {
    /// Clamped document length (`>= 1`, `<= u16::MAX`).
    pub doc_len: u16,
    /// Distinct terms, with all title terms (`tf_title > 0`) ordered first.
    pub terms: Vec<PreparedFtsTerm>,
    /// Number of leading entries in `terms` with `tf_title > 0`.
    pub title_count: u32,
    /// Approximate heap memory bytes occupied by this prepared document.
    pub approx_bytes: usize,
}

impl PreparedFtsDoc {
    /// Tokenizes, sorts, deduplicates, and groups `title` and `body` into a [`PreparedFtsDoc`]
    /// reusing `scratch`.
    pub fn from_text(title: &str, body: &str, scratch: &mut FtsInsertScratch) -> Self {
        scratch.tok.clear();
        let title_slots = scratch.tok.tokenize_field(title, true, 0);
        let body_base = if title_slots > 0 {
            title_slots.saturating_add(FIELD_POS_GAP)
        } else {
            0
        };
        let body_slots = scratch.tok.tokenize_field(body, false, body_base);
        let total_slots = title_slots.saturating_add(body_slots);

        let tok_buf = scratch.tok.tok_buf.as_str();
        scratch.tok.doc_tokens.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    tok_buf[a.1 as usize..a.2 as usize].cmp(&tok_buf[b.1 as usize..b.2 as usize])
                })
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| b.4.cmp(&a.4))
        });
        scratch.tok.doc_tokens.dedup_by(|later, earlier| {
            later.0 == earlier.0
                && later.3 == earlier.3
                && tok_buf[later.1 as usize..later.2 as usize]
                    == tok_buf[earlier.1 as usize..earlier.2 as usize]
        });

        let mut title_terms: Vec<PreparedFtsTerm> = Vec::new();
        let mut body_terms: Vec<PreparedFtsTerm> = Vec::new();
        let mut approx_bytes = 64usize;

        let mut i = 0usize;
        while i < scratch.tok.doc_tokens.len() {
            let (h, s, e, _, _) = scratch.tok.doc_tokens[i];
            let tok = &scratch.tok.tok_buf[s as usize..e as usize];
            let mut positions = Vec::new();
            let mut tf_title: u32 = 0;
            while i < scratch.tok.doc_tokens.len() {
                let (h2, s2, e2, pos, is_title) = scratch.tok.doc_tokens[i];
                if h2 != h || &scratch.tok.tok_buf[s2 as usize..e2 as usize] != tok {
                    break;
                }
                positions.push(pos);
                if is_title {
                    tf_title = tf_title.saturating_add(1);
                }
                i += 1;
            }
            let term: TermKey = StdArc::from(tok);
            approx_bytes = approx_bytes.saturating_add(
                48usize
                    .saturating_add(term.len())
                    .saturating_add(positions.len().saturating_mul(4)),
            );
            let tf_t = tf_title.min(u32::from(u16::MAX)) as u16;
            let entry = PreparedFtsTerm {
                term,
                positions,
                tf_title: tf_t,
            };
            if tf_t > 0 {
                title_terms.push(entry);
            } else {
                body_terms.push(entry);
            }
        }
        let title_count = u32::try_from(title_terms.len()).unwrap_or(u32::MAX);
        title_terms.append(&mut body_terms);
        let doc_len = total_slots.max(1).min(u32::from(u16::MAX)) as u16;
        Self {
            doc_len,
            terms: title_terms,
            title_count,
            approx_bytes,
        }
    }

    /// Computes only the clamped BM25 document length (`1..=u16::MAX`) for `(title, body)` without
    /// allocating per-term position vectors. Used during commit preparation to compute exact
    /// signed `total_doc_len_delta` on `UPDATE`/`DELETE` pre-images.
    pub fn doc_len_of_text(title: &str, body: &str, scratch: &mut FtsInsertScratch) -> u16 {
        scratch.tok.clear();
        let title_slots = scratch.tok.tokenize_field(title, true, 0);
        let body_base = if title_slots > 0 {
            title_slots.saturating_add(FIELD_POS_GAP)
        } else {
            0
        };
        let body_slots = scratch.tok.tokenize_field(body, false, body_base);
        let total_slots = title_slots.saturating_add(body_slots);
        total_slots.max(1).min(u32::from(u16::MAX)) as u16
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn tokenize_normalization_diacritics_and_compounds() {
        let toks = tokenize("Wi-Fi 7 USB-C Příliš žluťoučký kůň laptops", true);
        assert!(toks.contains(&"wifi".to_owned()));
        assert!(toks.contains(&"usbc".to_owned()));
        assert!(toks.contains(&"prili".to_owned()) || toks.contains(&"prilis".to_owned()));
        assert!(toks.contains(&"laptop".to_owned()));
    }

    #[test]
    fn varint_roundtrips_u32_and_u64() {
        let mut buf = Vec::new();
        for &v in &[0u32, 1, 127, 128, 16_384, u32::MAX] {
            buf.clear();
            encode_uvarint(v, &mut buf);
            let mut pos = 0;
            assert_eq!(decode_uvarint(&buf, &mut pos), Some(v));
            assert_eq!(pos, buf.len());
        }
        for &v in &[0u64, 1, 127, 128, u64::from(u32::MAX) + 77, u64::MAX] {
            buf.clear();
            encode_uvarint64(v, &mut buf);
            let mut pos = 0;
            assert_eq!(decode_uvarint64(&buf, &mut pos), Some(v));
            assert_eq!(pos, buf.len());
        }
    }

    #[test]
    fn prepared_fts_doc_matches_doc_len_of_text() {
        let mut scratch = FtsInsertScratch::default();
        let doc =
            PreparedFtsDoc::from_text("Quantum Photonics", "oled display usb-c", &mut scratch);
        let dl = PreparedFtsDoc::doc_len_of_text(
            "Quantum Photonics",
            "oled display usb-c",
            &mut scratch,
        );
        assert_eq!(doc.doc_len, dl);
        assert!(doc.title_count >= 2);
    }
}
