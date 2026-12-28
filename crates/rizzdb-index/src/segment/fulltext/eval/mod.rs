//! Wait-free 64-bit multi-segment Full-Text Search evaluation (`ADR-0083`, `ADR-0046`):
//! - Exact global BM25 statistics (`doc_count`, `total_doc_len`) summed over segments + deltas;
//! - Multi-layer masked term/prefix/typo/phrase resolution with zero-copy single-base fast path;
//! - Exact 64-bit Okapi BM25 Block-Max WAND scoring (`k1 = 1.2`, `b = 0.75`, 2× title weight,
//!   0.75 prefix boost, 0.55 typo boost, bit-identical to brute-force Okapi BM25).

use rizzdb_core::FxMap;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{ColumnId, IndexId, Result, TableId, Timestamp};

use crate::fts::automaton::{for_each_edit_distance_one, is_damerau_lev1_chars};
use crate::fts::tokenize::parse_query;
use crate::pbitmap::Candidates;

use super::format::{FtsDictEntry, FtsSegmentReader};
use super::{DocLenBlock, FtsDelta, PositionList64, PostingList64, WAND_BLOCK_SHIFT};

mod score;
mod search;
#[cfg(test)]
mod tests;
pub(crate) mod wand;

use score::*;
use wand::*;

pub(super) const MAX_PREFIX_EXPANSIONS: usize = 64;
pub(super) const MAX_TYPO_EXPANSIONS: usize = 16;
pub(super) const BM25_K1: f32 = 1.2;
pub(super) const BM25_B: f32 = 0.75;
pub(super) const PREFIX_BOOST: f32 = 0.75;
pub(super) const TYPO_BOOST: f32 = 0.55;

/// Result of [`FtsSnapshot::search`] / [`FtsSnapshot::search_with_overlay`].
#[derive(Clone, Debug)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct FtsSearchResult64 {
    /// Exact total number of matching documents (after intersecting with `filter`, if any).
    pub total_hits: u64,
    /// Exact 64-bit roaring bitmap of all matching document IDs.
    pub matched: Candidates,
    /// Up to `limit` top-ranked `(doc_id: u64, bm25_score)` pairs in descending score order.
    pub top_docs: Vec<(u64, f32)>,
    /// Whether any query token used edit-distance-1 typo fallback.
    pub used_typo_fallback: bool,
}

/// Result tuple `(total_hits, top_docs, used_typo_fallback)` returned by top-K methods.
pub type FtsTopKResult64 = (u64, Vec<(u64, f32)>, bool);

/// Wait-free O(1)-cloned snapshot of a segmented full-text index (`ADR-0083`).
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct FtsSnapshot {
    /// Index ID.
    pub index: IndexId,
    /// Table ID.
    pub table: TableId,
    /// Indexed column IDs (`columns[0]` = title).
    pub columns: Vec<ColumnId>,
    /// Optional compacted base `.seg` reader.
    pub base: Option<Arc<FtsSegmentReader>>,
    /// Chronological delta `.seg` readers (oldest first, at most 4).
    pub deltas: Vec<Arc<FtsSegmentReader>>,
    /// Chronological frozen in-memory deltas awaiting flush.
    pub frozen: Vec<Arc<FtsDelta>>,
    /// Active in-memory delta (O(1) persistent `PMap`/`PBitmap` clone).
    pub active: FtsDelta,
    /// Minimum MVCC snapshot timestamp covered by this snapshot.
    pub lower: Timestamp,
    /// Latest commit timestamp applied to this index.
    pub upper: Timestamp,
}

pub(super) type PostingPair64 = (Arc<PostingList64>, Option<Arc<PostingList64>>);

#[inline]
fn posting_pair_bytes(all: &PostingList64, title: Option<&Arc<PostingList64>>) -> usize {
    usize::try_from(
        all.approx_bytes()
            .saturating_add(title.map_or(0, |t| t.approx_bytes())),
    )
    .unwrap_or(usize::MAX)
}

#[inline]
fn charge_posting_pair(
    held: &mut Reservation<'_>,
    all: &PostingList64,
    title: Option<&Arc<PostingList64>>,
) -> Result<()> {
    let bytes = posting_pair_bytes(all, title);
    if bytes > 0 {
        held.grow(bytes)?;
    }
    Ok(())
}

// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(super) struct ResolvedToken64 {
    bitmap: Arc<Candidates>,
    exact: Option<PostingPair64>,
    expanded: Vec<(Arc<PostingList64>, Option<Arc<PostingList64>>, f32)>,
}

impl ResolvedToken64 {
    #[inline]
    pub(super) fn bitmap_len(&self) -> u64 {
        self.bitmap.len()
    }
}

/// Logical layer in chronological order (oldest -> newest) for uniform multi-segment resolution.
pub(super) enum Layer<'a> {
    Seg(&'a FtsSegmentReader),
    Delta(&'a FtsDelta),
}

// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(super) struct LayerPlan<'a> {
    layers: Vec<Layer<'a>>,
    masks: Vec<Candidates>,
    single_clean_base: Option<&'a FtsSegmentReader>,
}

impl<'a> LayerPlan<'a> {
    pub(super) fn build(
        snap: &'a FtsSnapshot,
        overlay: Option<(&Candidates, &'a FtsDelta)>,
        res: &dyn Resources,
        held: &mut Reservation<'_>,
    ) -> Result<Self> {
        let mut layers: Vec<Layer<'a>> = Vec::new();
        if let Some(b) = &snap.base {
            layers.push(Layer::Seg(b.as_ref()));
        }
        for d in &snap.deltas {
            layers.push(Layer::Seg(d.as_ref()));
        }
        for f in &snap.frozen {
            if !f.is_empty() {
                layers.push(Layer::Delta(f.as_ref()));
            }
        }
        if !snap.active.is_empty() {
            layers.push(Layer::Delta(&snap.active));
        }

        if overlay.is_none()
            && layers.len() == 1
            && let Layer::Seg(b) = layers[0]
            && b.meta().is_base
        {
            return Ok(Self {
                layers,
                masks: vec![Candidates::new()],
                single_clean_base: Some(b),
            });
        }

        let base_layers = layers.len();
        if let Some((_, ov)) = overlay
            && !ov.is_empty()
        {
            layers.push(Layer::Delta(ov));
        }

        let n = layers.len();
        let mut masks = vec![Candidates::new(); n];
        let mut running = Candidates::new();
        for i in (0..n).rev() {
            res.check_cancel()?;
            if i < base_layers
                && i + 1 == base_layers
                && let Some((affected, _)) = overlay
            {
                running.or_assign(affected);
            }
            let mask_bytes = usize::try_from(running.heap_bytes()).unwrap_or(usize::MAX);
            if mask_bytes > 0 {
                held.grow(mask_bytes)?;
            }
            masks[i] = running.clone();
            match layers[i] {
                Layer::Seg(s) => {
                    running.or_assign(&s.meta().deleted);
                    running.or_assign(&s.meta().written_docs);
                }
                Layer::Delta(d) => {
                    running.or_assign_pbitmap(&d.deleted);
                    running.or_assign_pbitmap(&d.written);
                }
            }
        }
        Ok(Self {
            layers,
            masks,
            single_clean_base: None,
        })
    }

    pub(super) fn resolve_exact(
        &self,
        term: &str,
        need_title: bool,
        held: &mut Reservation<'_>,
    ) -> Result<Option<PostingPair64>> {
        if let Some(b) = self.single_clean_base {
            let Some(entry) = b.lookup_term(term)? else {
                return Ok(None);
            };
            let all = b.read_all_posting(entry.all)?;
            let title = if need_title {
                match entry.title {
                    Some(tr) => Some(b.read_title_posting(tr, &all)?),
                    None => None,
                }
            } else {
                None
            };
            charge_posting_pair(held, &all, title.as_ref())?;
            return Ok(Some((all, title)));
        }

        let mut acc: Option<PostingPair64> = None;
        let mut acc_charged = 0usize;
        for (layer, mask) in self.layers.iter().zip(self.masks.iter()) {
            let (pair, fresh_bytes) = match layer {
                Layer::Seg(s) => {
                    let Some(entry) = s.lookup_term(term)? else {
                        continue;
                    };
                    let raw_all = s.read_all_posting(entry.all)?;
                    let filtered_all = if mask.is_empty() {
                        raw_all
                    } else {
                        let Some(sub) = raw_all.subtract_docs(mask) else {
                            continue;
                        };
                        Arc::new(sub)
                    };
                    let filtered_title = if need_title {
                        match entry.title {
                            Some(crate::segment::fulltext::format::FtsTitleRef::SameAsAll) => {
                                Some(Arc::clone(&filtered_all))
                            }
                            Some(tr) => {
                                let raw_t = s.read_title_posting(tr, &filtered_all)?;
                                if mask.is_empty() {
                                    Some(raw_t)
                                } else {
                                    raw_t.subtract_docs(mask).map(Arc::new)
                                }
                            }
                            None => None,
                        }
                    } else {
                        None
                    };
                    let retained = posting_pair_bytes(&filtered_all, filtered_title.as_ref());
                    ((filtered_all, filtered_title), retained)
                }
                Layer::Delta(d) => {
                    let key: Arc<str> = Arc::from(term);
                    let Some(td) = d.terms.get(&key) else {
                        continue;
                    };
                    let raw_all = td.to_all_posting();
                    let filtered_all = if mask.is_empty() {
                        raw_all
                    } else {
                        let Some(sub) = raw_all.subtract_docs(mask) else {
                            continue;
                        };
                        sub
                    };
                    let mut fresh =
                        usize::try_from(filtered_all.approx_bytes()).unwrap_or(usize::MAX);
                    let filtered_title = if need_title {
                        td.to_title_posting().and_then(|tp| {
                            if mask.is_empty() {
                                Some(tp)
                            } else {
                                tp.subtract_docs(mask)
                            }
                        })
                    } else {
                        None
                    };
                    if let Some(ref ft) = filtered_title {
                        fresh = fresh.saturating_add(
                            usize::try_from(ft.approx_bytes()).unwrap_or(usize::MAX),
                        );
                    }
                    (
                        (Arc::new(filtered_all), filtered_title.map(Arc::new)),
                        fresh,
                    )
                }
            };
            acc = Some(match acc {
                None => {
                    if fresh_bytes > 0 {
                        held.grow(fresh_bytes)?;
                        acc_charged = fresh_bytes;
                    }
                    pair
                }
                Some((a_all, a_title)) => {
                    let merged_all = Arc::new(a_all.merge_disjoint(&pair.0));
                    let merged_title = match (a_title, pair.1) {
                        (None, None) => None,
                        (Some(t), None) | (None, Some(t)) => Some(t),
                        (Some(t1), Some(t2)) => Some(Arc::new(t1.merge_disjoint(&t2))),
                    };
                    let new_bytes = usize::try_from(
                        merged_all
                            .approx_bytes()
                            .saturating_add(merged_title.as_ref().map_or(0, |t| t.approx_bytes())),
                    )
                    .unwrap_or(usize::MAX);
                    if new_bytes > acc_charged {
                        held.grow(new_bytes - acc_charged)?;
                    } else {
                        held.shrink(acc_charged - new_bytes);
                    }
                    acc_charged = new_bytes;
                    (merged_all, merged_title)
                }
            });
        }
        Ok(acc)
    }

    pub(super) fn resolve_positions(
        &self,
        term: &str,
        held: &mut Reservation<'_>,
    ) -> Result<Option<Arc<PositionList64>>> {
        if let Some(b) = self.single_clean_base {
            let Some(entry) = b.lookup_term(term)? else {
                return Ok(None);
            };
            let pl = b.read_positions(entry.all)?;
            let bytes = usize::try_from(pl.approx_bytes()).unwrap_or(usize::MAX);
            if bytes > 0 {
                held.grow(bytes)?;
            }
            return Ok(Some(pl));
        }

        let mut acc: Option<Arc<PositionList64>> = None;
        let mut acc_charged = 0usize;
        for (layer, mask) in self.layers.iter().zip(self.masks.iter()) {
            let part = match layer {
                Layer::Seg(s) => {
                    let Some(entry) = s.lookup_term(term)? else {
                        continue;
                    };
                    let raw = s.read_positions(entry.all)?;
                    if mask.is_empty() {
                        raw
                    } else {
                        let f = raw.filter_out(mask);
                        if f.doc_ids.is_empty() {
                            continue;
                        }
                        Arc::new(f)
                    }
                }
                Layer::Delta(d) => {
                    let key: Arc<str> = Arc::from(term);
                    let Some(td) = d.terms.get(&key) else {
                        continue;
                    };
                    let raw = td.to_position_list();
                    let f = if mask.is_empty() {
                        raw
                    } else {
                        raw.filter_out(mask)
                    };
                    if f.doc_ids.is_empty() {
                        continue;
                    }
                    Arc::new(f)
                }
            };
            acc = Some(match acc {
                None => {
                    let bytes = usize::try_from(part.approx_bytes()).unwrap_or(usize::MAX);
                    if bytes > 0 {
                        held.grow(bytes)?;
                        acc_charged = bytes;
                    }
                    part
                }
                Some(prev) => {
                    let merged = Arc::new(PositionList64::merge_disjoint(&prev, &part));
                    let new_bytes = usize::try_from(merged.approx_bytes()).unwrap_or(usize::MAX);
                    if new_bytes > acc_charged {
                        held.grow(new_bytes - acc_charged)?;
                    } else {
                        held.shrink(acc_charged - new_bytes);
                    }
                    acc_charged = new_bytes;
                    merged
                }
            });
        }
        Ok(acc)
    }

    pub(super) fn resolve_prefix(
        &self,
        prefix: &str,
        skip_exact: bool,
        need_title: bool,
        res: &dyn Resources,
        held: &mut Reservation<'_>,
    ) -> Result<Vec<(String, PostingPair64)>> {
        if prefix.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(s) = self.single_clean_base {
            let mut out = Vec::new();
            let start = s.first_block_for_prefix(prefix);
            for bidx in start..s.meta().dict_dir.len() {
                if (bidx & 0x7) == 0 {
                    res.check_cancel()?;
                }
                let first = s.meta().dict_dir[bidx].first_term.as_ref();
                if first > prefix && !first.starts_with(prefix) {
                    break;
                }
                let blk = s.read_dict_block(bidx)?;
                let pos = blk.partition_point(|e| e.term.as_ref() < prefix);
                for e in &blk[pos..] {
                    if !e.term.starts_with(prefix) {
                        break;
                    }
                    if skip_exact && e.term.as_ref() == prefix {
                        continue;
                    }
                    let all = s.read_all_posting(e.all)?;
                    let title = if need_title {
                        match e.title {
                            Some(tr) => Some(s.read_title_posting(tr, &all)?),
                            None => None,
                        }
                    } else {
                        None
                    };
                    charge_posting_pair(held, &all, title.as_ref())?;
                    out.push((e.term.to_string(), (all, title)));
                    if out.len() >= MAX_PREFIX_EXPANSIONS {
                        return Ok(out);
                    }
                }
            }
            return Ok(out);
        }
        // Collect up to `MAX_PREFIX_EXPANSIONS` *live* matching terms per layer so neither dead
        // terms masked by newer layers nor earlier layers' vocabularies can starve live matches in
        // later layers. The sorted union's first `MAX_PREFIX_EXPANSIONS` entries are guaranteed
        // identical to a fully merged single segment.
        let mut names: BTreeMap<String, ()> = BTreeMap::new();
        for (layer, mask) in self.layers.iter().zip(self.masks.iter()) {
            res.check_cancel()?;
            let mut layer_live = 0usize;
            match layer {
                Layer::Seg(s) => {
                    let start = s.first_block_for_prefix(prefix);
                    for bidx in start..s.meta().dict_dir.len() {
                        if (bidx & 0x7) == 0 {
                            res.check_cancel()?;
                        }
                        let first = s.meta().dict_dir[bidx].first_term.as_ref();
                        if first > prefix && !first.starts_with(prefix) {
                            break;
                        }
                        let blk = s.read_dict_block(bidx)?;
                        let pos = blk.partition_point(|e| e.term.as_ref() < prefix);
                        for e in &blk[pos..] {
                            if !e.term.starts_with(prefix) {
                                break;
                            }
                            if skip_exact && e.term.as_ref() == prefix {
                                continue;
                            }
                            let is_live = if mask.is_empty() {
                                true
                            } else {
                                s.read_all_posting(e.all)?.subtract_docs(mask).is_some()
                            };
                            if !is_live {
                                continue;
                            }
                            names.entry(e.term.to_string()).or_insert(());
                            layer_live += 1;
                            if layer_live >= MAX_PREFIX_EXPANSIONS {
                                break;
                            }
                        }
                        if layer_live >= MAX_PREFIX_EXPANSIONS {
                            break;
                        }
                    }
                }
                Layer::Delta(d) => {
                    let key: Arc<str> = Arc::from(prefix);
                    for (scanned, (t, td)) in d
                        .terms
                        .range((Bound::Included(key), Bound::Unbounded))
                        .enumerate()
                    {
                        if (scanned & 0xff) == 0 {
                            res.check_cancel()?;
                        }
                        if !t.starts_with(prefix) {
                            break;
                        }
                        if skip_exact && t.as_ref() == prefix {
                            continue;
                        }
                        let is_live = if mask.is_empty() {
                            !td.positions.is_empty()
                        } else {
                            td.positions
                                .iter()
                                .any(|(&doc_id, _)| !mask.contains(doc_id))
                        };
                        if !is_live {
                            continue;
                        }
                        names.entry(t.to_string()).or_insert(());
                        layer_live += 1;
                        if layer_live >= MAX_PREFIX_EXPANSIONS {
                            break;
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        for term in names.into_keys() {
            if out.len() >= MAX_PREFIX_EXPANSIONS {
                break;
            }
            res.check_cancel()?;
            if let Some(pair) = self.resolve_exact(&term, need_title, held)? {
                out.push((term, pair));
            }
        }
        Ok(out)
    }

    pub(super) fn collect_typos(
        &self,
        tok: &str,
        need_title: bool,
        res: &dyn Resources,
        held: &mut Reservation<'_>,
    ) -> Result<Vec<(String, PostingPair64)>> {
        if let Some(s) = self.single_clean_base
            && tok.len() <= 30
            && tok.is_ascii()
        {
            let mut hit_cands: Vec<(usize, String)> = Vec::new();
            for_each_edit_distance_one(tok, |cand| {
                if let Some(bidx) = s.block_for_term(cand)
                    && s.meta().dict_dir[bidx].bloom.may_contain(cand)
                {
                    hit_cands.push((bidx, cand.to_owned()));
                }
                true
            });
            hit_cands.sort_unstable();
            hit_cands.dedup();
            let mut out = Vec::new();
            let mut cur_blk: Option<(usize, Arc<Vec<FtsDictEntry>>)> = None;
            for (bidx, cand) in hit_cands {
                if out.len() >= MAX_TYPO_EXPANSIONS {
                    break;
                }
                res.check_cancel()?;
                let blk = match &cur_blk {
                    Some((i, b)) if *i == bidx => Arc::clone(b),
                    _ => {
                        let b = s.read_dict_block(bidx)?;
                        cur_blk = Some((bidx, Arc::clone(&b)));
                        b
                    }
                };
                if let Ok(idx) = blk.binary_search_by(|e| e.term.as_ref().cmp(cand.as_str())) {
                    let e = &blk[idx];
                    let all = s.read_all_posting(e.all)?;
                    let title = if need_title {
                        match e.title {
                            Some(tr) => Some(s.read_title_posting(tr, &all)?),
                            None => None,
                        }
                    } else {
                        None
                    };
                    charge_posting_pair(held, &all, title.as_ref())?;
                    out.push((cand, (all, title)));
                }
            }
            return Ok(out);
        }

        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        fn insert_top_k(
            names: &mut std::collections::BTreeSet<String>,
            term: &str,
            held: &mut Reservation<'_>,
        ) -> Result<()> {
            if names.contains(term) {
                return Ok(());
            }
            if names.len() >= MAX_TYPO_EXPANSIONS {
                if let Some(last) = names.last()
                    && term >= last.as_str()
                {
                    return Ok(());
                }
                if let Some(evicted) = names.pop_last() {
                    held.shrink(evicted.len().saturating_add(48));
                }
            }
            held.grow(term.len().saturating_add(48))?;
            names.insert(term.to_owned());
            Ok(())
        }

        // Fast path: enumerate Damerau-Levenshtein-1 edits for short ASCII tokens, streaming
        // one dict block at a time per segment layer (no unbounded `seen_blocks` cache) and
        // maintaining the lexicographically smallest `MAX_TYPO_EXPANSIONS` live terms.
        if tok.len() <= 30 && tok.is_ascii() {
            for (layer, mask) in self.layers.iter().zip(self.masks.iter()) {
                res.check_cancel()?;
                match layer {
                    Layer::Seg(s) => {
                        let mut hit_cands: Vec<(usize, String)> = Vec::new();
                        let mut cancel_err: Option<rizzdb_core::Error> = None;
                        let mut edits_seen = 0usize;
                        for_each_edit_distance_one(tok, |cand| {
                            edits_seen += 1;
                            if (edits_seen & 0xff) == 0
                                && let Err(e) = res.check_cancel()
                            {
                                cancel_err = Some(e);
                                return false;
                            }
                            if let Some(bidx) = s.block_for_term(cand)
                                && s.meta().dict_dir[bidx].bloom.may_contain(cand)
                            {
                                hit_cands.push((bidx, cand.to_owned()));
                            }
                            true
                        });
                        if let Some(e) = cancel_err {
                            return Err(e);
                        }
                        hit_cands.sort_unstable();
                        hit_cands.dedup();
                        let mut cur_blk: Option<(usize, Arc<Vec<FtsDictEntry>>)> = None;
                        for (bidx, cand) in hit_cands {
                            if names.len() >= MAX_TYPO_EXPANSIONS
                                && names
                                    .last()
                                    .is_some_and(|last| cand.as_str() >= last.as_str())
                            {
                                break;
                            }
                            res.check_cancel()?;
                            let blk = match &cur_blk {
                                Some((i, b)) if *i == bidx => Arc::clone(b),
                                _ => {
                                    let b = s.read_dict_block(bidx)?;
                                    cur_blk = Some((bidx, Arc::clone(&b)));
                                    b
                                }
                            };
                            if let Ok(idx) =
                                blk.binary_search_by(|e| e.term.as_ref().cmp(cand.as_str()))
                            {
                                let is_live = if mask.is_empty() {
                                    true
                                } else {
                                    s.read_all_posting(blk[idx].all)?
                                        .subtract_docs(mask)
                                        .is_some()
                                };
                                if is_live {
                                    insert_top_k(&mut names, &cand, held)?;
                                }
                            }
                        }
                    }
                    Layer::Delta(d) => {
                        let mut loop_err: Option<rizzdb_core::Error> = None;
                        let mut edits_seen = 0usize;
                        for_each_edit_distance_one(tok, |cand| {
                            edits_seen += 1;
                            if (edits_seen & 0xff) == 0
                                && let Err(e) = res.check_cancel()
                            {
                                loop_err = Some(e);
                                return false;
                            }
                            let key: Arc<str> = Arc::from(cand);
                            if let Some(td) = d.terms.get(&key) {
                                let is_live = if mask.is_empty() {
                                    !td.positions.is_empty()
                                } else {
                                    td.positions
                                        .iter()
                                        .any(|(&doc_id, _)| !mask.contains(doc_id))
                                };
                                if is_live && let Err(e) = insert_top_k(&mut names, cand, held) {
                                    loop_err = Some(e);
                                    return false;
                                }
                            }
                            true
                        });
                        if let Some(e) = loop_err {
                            return Err(e);
                        }
                    }
                }
            }
        } else {
            // Character-level Damerau-Levenshtein-1 fallback for long (> 30 B) or non-ASCII tokens.
            for (layer, mask) in self.layers.iter().zip(self.masks.iter()) {
                res.check_cancel()?;
                match layer {
                    Layer::Seg(s) => {
                        for bidx in 0..s.meta().dict_dir.len() {
                            if (bidx & 0x7) == 0 {
                                res.check_cancel()?;
                            }
                            if names.len() >= MAX_TYPO_EXPANSIONS
                                && names.last().is_some_and(|last| {
                                    s.meta().dict_dir[bidx].first_term.as_ref() >= last.as_str()
                                })
                            {
                                break;
                            }
                            let blk = s.read_dict_block(bidx)?;
                            for (eidx, e) in blk.iter().enumerate() {
                                if (eidx & 0xff) == 0 {
                                    res.check_cancel()?;
                                }
                                if names.len() >= MAX_TYPO_EXPANSIONS
                                    && names
                                        .last()
                                        .is_some_and(|last| e.term.as_ref() >= last.as_str())
                                {
                                    break;
                                }
                                if is_damerau_lev1_chars(tok, e.term.as_ref()) {
                                    let is_live = if mask.is_empty() {
                                        true
                                    } else {
                                        s.read_all_posting(e.all)?.subtract_docs(mask).is_some()
                                    };
                                    if is_live {
                                        insert_top_k(&mut names, e.term.as_ref(), held)?;
                                    }
                                }
                            }
                        }
                    }
                    Layer::Delta(d) => {
                        for (tidx, (t, td)) in d.terms.iter().enumerate() {
                            if (tidx & 0xff) == 0 {
                                res.check_cancel()?;
                            }
                            if names.len() >= MAX_TYPO_EXPANSIONS
                                && names.last().is_some_and(|last| t.as_ref() >= last.as_str())
                            {
                                break;
                            }
                            if is_damerau_lev1_chars(tok, t.as_ref()) {
                                let is_live = if mask.is_empty() {
                                    !td.positions.is_empty()
                                } else {
                                    td.positions
                                        .iter()
                                        .any(|(&doc_id, _)| !mask.contains(doc_id))
                                };
                                if is_live {
                                    insert_top_k(&mut names, t.as_ref(), held)?;
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut out = Vec::new();
        for term in names {
            if out.len() >= MAX_TYPO_EXPANSIONS {
                break;
            }
            res.check_cancel()?;
            if let Some(pair) = self.resolve_exact(&term, need_title, held)? {
                out.push((term, pair));
            }
        }
        Ok(out)
    }

    /// Looks up `doc_id`'s document length across layers (newest -> oldest).
    pub(super) fn doc_len(&self, doc_id: u64) -> Result<Option<u16>> {
        if let Some(b) = self.single_clean_base {
            return b.doc_len(doc_id);
        }
        for (layer, mask) in self.layers.iter().zip(self.masks.iter()).rev() {
            if mask.contains(doc_id) {
                continue;
            }
            match layer {
                Layer::Delta(d) => {
                    if let Some(&dl) = d.doc_lengths.get(&doc_id) {
                        return Ok(Some(dl));
                    }
                }
                Layer::Seg(s) => {
                    if let Some(dl) = s.doc_len(doc_id)? {
                        return Ok(Some(dl));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Global minimum non-zero document length across all layers (used for sound WAND upper bounds).
    pub(super) fn global_min_dl(&self) -> u16 {
        let mut gmin = 0u16;
        for layer in &self.layers {
            let m = match layer {
                Layer::Seg(s) => s.meta().global_min_dl,
                Layer::Delta(d) => d.min_doc_len(),
            };
            if m > 0 && (gmin == 0 || m < gmin) {
                gmin = m;
            }
        }
        gmin.max(1)
    }
}
