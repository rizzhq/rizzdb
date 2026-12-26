//! Wait-free 64-bit multi-segment Full-Text Search evaluation (`ADR-0083`, `ADR-0046`):
//! - Exact global BM25 statistics (`doc_count`, `total_doc_len`) summed over segments + deltas;
//! - Multi-layer masked term/prefix/typo/phrase resolution with zero-copy single-base fast path;
//! - Exact 64-bit Okapi BM25 Block-Max WAND scoring (`k1 = 1.2`, `b = 0.75`, 2× title weight,
//!   0.75 prefix boost, 0.55 typo boost, bit-identical to brute-force Okapi BM25).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{ColumnId, IndexId, Result, TableId, Timestamp};

use crate::fts::automaton::{for_each_edit_distance_one, is_damerau_lev1_chars};
use crate::fts::tokenize::parse_query;
use crate::pbitmap::Candidates;

use super::format::{FtsDictEntry, FtsSegmentReader};
use super::{DocLenBlock, FtsDelta, PositionList64, PostingList64, WAND_BLOCK_SHIFT};

const MAX_PREFIX_EXPANSIONS: usize = 64;
const MAX_TYPO_EXPANSIONS: usize = 16;
const BM25_K1: f32 = 1.2;
const BM25_B: f32 = 0.75;
const PREFIX_BOOST: f32 = 0.75;
const TYPO_BOOST: f32 = 0.55;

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

type PostingPair64 = (Arc<PostingList64>, Option<Arc<PostingList64>>);

// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
struct ResolvedToken64 {
    bitmap: Arc<Candidates>,
    exact: Option<PostingPair64>,
    expanded: Vec<(Arc<PostingList64>, Option<Arc<PostingList64>>, f32)>,
}

impl ResolvedToken64 {
    #[inline]
    fn bitmap_len(&self) -> u64 {
        self.bitmap.len()
    }
}

/// Logical layer in chronological order (oldest -> newest) for uniform multi-segment resolution.
enum Layer<'a> {
    Seg(&'a FtsSegmentReader),
    Delta(&'a FtsDelta),
}

// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
struct LayerPlan<'a> {
    layers: Vec<Layer<'a>>,
    masks: Vec<Candidates>,
    single_clean_base: Option<&'a FtsSegmentReader>,
}

impl<'a> LayerPlan<'a> {
    fn build(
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

    fn resolve_exact(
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
                    let mut fresh = 0usize;
                    let filtered_all = if mask.is_empty() {
                        raw_all
                    } else {
                        let Some(sub) = raw_all.subtract_docs(mask) else {
                            continue;
                        };
                        fresh = fresh.saturating_add(
                            usize::try_from(sub.approx_bytes()).unwrap_or(usize::MAX),
                        );
                        Arc::new(sub)
                    };
                    let filtered_title = if need_title {
                        match entry.title {
                            Some(tr) => {
                                let raw_t = s.read_title_posting(tr, &filtered_all)?;
                                if mask.is_empty() {
                                    Some(raw_t)
                                } else {
                                    raw_t.subtract_docs(mask).map(|sub| {
                                        fresh = fresh.saturating_add(
                                            usize::try_from(sub.approx_bytes())
                                                .unwrap_or(usize::MAX),
                                        );
                                        Arc::new(sub)
                                    })
                                }
                            }
                            None => None,
                        }
                    } else {
                        None
                    };
                    ((filtered_all, filtered_title), fresh)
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

    fn resolve_positions(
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

    fn resolve_prefix(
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

    fn collect_typos(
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
    fn doc_len(&self, doc_id: u64) -> Result<Option<u16>> {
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
    fn global_min_dl(&self) -> u16 {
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

impl FtsSnapshot {
    /// Creates an empty snapshot for a newly created index covering `lower..=upper`.
    pub fn empty(
        index: IndexId,
        table: TableId,
        columns: Vec<ColumnId>,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Self {
        Self {
            index,
            table,
            columns,
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: FtsDelta::empty(),
            lower,
            upper,
        }
    }

    /// Whether this snapshot covers `read_ts` (`lower <= read_ts`).
    ///
    /// Commits touching indexed columns apply synchronously inside `CommitSection` before
    /// `visible_ts` advances, so any valid snapshot `read_ts <= visible_ts` with `lower <= read_ts`
    /// is covered even when unrelated tables advance `visible_ts` past `self.upper`.
    #[inline]
    pub fn covers(&self, read_ts: Timestamp) -> bool {
        self.lower <= read_ts
    }

    /// Exact live document count summed across base + deltas + frozen + active.
    pub fn doc_count(&self) -> u64 {
        let mut total: i64 = self.base.as_ref().map_or(0, |b| b.meta().doc_count_delta);
        for d in &self.deltas {
            total += d.meta().doc_count_delta;
        }
        for f in &self.frozen {
            total += f.doc_count_delta;
        }
        total += self.active.doc_count_delta;
        total.max(0) as u64
    }

    /// Exact total document length summed across base + deltas + frozen + active.
    pub fn total_doc_len(&self) -> u64 {
        let mut total: i64 = self
            .base
            .as_ref()
            .map_or(0, |b| b.meta().total_doc_len_delta);
        for d in &self.deltas {
            total += d.meta().total_doc_len_delta;
        }
        for f in &self.frozen {
            total += f.total_doc_len_delta;
        }
        total += self.active.total_doc_len_delta;
        total.max(0) as u64
    }

    /// Vocabulary size estimate (exact when only a single base segment or single active delta).
    pub fn vocab_size(&self) -> usize {
        if self.deltas.is_empty() && self.frozen.is_empty() && self.active.is_empty() {
            return self
                .base
                .as_ref()
                .map_or(0, |b| b.meta().vocab_size as usize);
        }
        if self.base.is_none() && self.deltas.is_empty() && self.frozen.is_empty() {
            return self.active.terms.len();
        }
        let mut v = self
            .base
            .as_ref()
            .map_or(0usize, |b| b.meta().vocab_size as usize);
        for d in &self.deltas {
            v = v.saturating_add(d.meta().vocab_size as usize);
        }
        for f in &self.frozen {
            v = v.saturating_add(f.terms.len());
        }
        v.saturating_add(self.active.terms.len())
    }

    /// Approximate resident memory of this snapshot (delta bytes + tiny segment metadata directories).
    pub fn memory_bytes(&self) -> u64 {
        let mut b = self.active.approx_bytes();
        for f in &self.frozen {
            b = b.saturating_add(f.approx_bytes());
        }
        if let Some(base) = &self.base {
            b = b.saturating_add(base.meta().memory_bytes());
        }
        for d in &self.deltas {
            b = b.saturating_add(d.meta().memory_bytes());
        }
        b
    }

    /// Exact 64-bit set of rows mutated strictly after `read_ts` (`ts > read_ts`).
    pub fn dirty_after(&self, read_ts: Timestamp) -> Candidates {
        let mut out = Candidates::new();
        if read_ts >= self.upper {
            return out;
        }
        if let Some(b) = &self.base {
            b.accumulate_dirty_after(read_ts, &mut out);
        }
        for d in &self.deltas {
            d.accumulate_dirty_after(read_ts, &mut out);
        }
        for f in &self.frozen {
            f.accumulate_dirty_after(read_ts, &mut out);
        }
        self.active.accumulate_dirty_after(read_ts, &mut out);
        out
    }

    /// Looks up the live document length of `doc_id` at `self.upper` (`None` if deleted/absent).
    pub fn doc_len_at_upper(&self, doc_id: u64) -> Result<Option<u16>> {
        Ok(self.doc_lens_at_upper_sorted(&[doc_id])?[0])
    }

    /// Batched lookup of live document lengths at `self.upper` for strictly ascending `doc_ids`.
    /// Walks layers newest-to-oldest without materializing `LayerPlan` masks and caches the active
    /// 4,096-doc `DocLenBlock` on `self.base` across sorted IDs so FTS updates/deletes avoid
    /// reading full text columns from LSM storage even across consecutive transactions.
    pub fn doc_lens_at_upper_sorted(&self, sorted_doc_ids: &[u64]) -> Result<Vec<Option<u16>>> {
        if sorted_doc_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(sorted_doc_ids.len());
        let base_dir = self.base.as_ref().map(|b| b.meta().doc_len_dir.as_slice());
        let mut base_block_idx = 0usize;
        let mut base_cached: Option<(usize, Arc<DocLenBlock>)> = None;

        'doc: for &doc_id in sorted_doc_ids {
            // 1. Active in-memory delta (newest).
            if !self.active.is_empty() {
                if let Some(&dl) = self.active.doc_lengths.get(&doc_id) {
                    out.push(Some(dl));
                    continue 'doc;
                }
                if self.active.deleted.contains(doc_id) {
                    out.push(None);
                    continue 'doc;
                }
            }
            // 2. Frozen in-memory deltas (newest -> oldest).
            for f in self.frozen.iter().rev() {
                if let Some(&dl) = f.doc_lengths.get(&doc_id) {
                    out.push(Some(dl));
                    continue 'doc;
                }
                if f.deleted.contains(doc_id) {
                    out.push(None);
                    continue 'doc;
                }
            }
            // 3. Flushed delta segments (newest -> oldest).
            for s in self.deltas.iter().rev() {
                if s.meta().written_docs.contains(doc_id) {
                    out.push(s.doc_len(doc_id)?);
                    continue 'doc;
                }
                if s.meta().deleted.contains(doc_id) {
                    out.push(None);
                    continue 'doc;
                }
            }
            // 4. Base segment (cached monotonic 4,096-doc DocLenBlock cursor).
            if let (Some(b), Some(dir)) = (self.base.as_ref(), base_dir) {
                while base_block_idx < dir.len() && dir[base_block_idx].last_doc_id < doc_id {
                    base_block_idx += 1;
                }
                if base_block_idx >= dir.len() || doc_id < dir[base_block_idx].first_doc_id {
                    out.push(None);
                } else {
                    let blk = match &base_cached {
                        Some((i, blk)) if *i == base_block_idx => Arc::clone(blk),
                        _ => {
                            let blk = b.read_doc_len_block(base_block_idx)?;
                            base_cached = Some((base_block_idx, Arc::clone(&blk)));
                            blk
                        }
                    };
                    out.push(blk.get(doc_id));
                }
            } else {
                out.push(None);
            }
        }
        Ok(out)
    }

    /// Computes exact `(eff_doc_count, eff_total_doc_len)` for `(self \ affected) ∪ overlay`.
    fn overlay_corpus_stats(
        &self,
        affected: &Candidates,
        overlay: &FtsDelta,
        res: &dyn Resources,
    ) -> Result<(u64, u64)> {
        let mut eff_docs = self.doc_count();
        let mut eff_total_len = self.total_doc_len();
        if !affected.is_empty() {
            let mut stats_held = Reservation::new(res);
            let plan = LayerPlan::build(self, None, res, &mut stats_held)?;
            for (idx, doc_id) in affected.iter().enumerate() {
                if (idx & 0xff) == 0 {
                    res.check_cancel()?;
                }
                if let Some(old_dl) = plan.doc_len(doc_id)?
                    && old_dl > 0
                {
                    eff_docs = eff_docs.saturating_sub(1);
                    eff_total_len = eff_total_len.saturating_sub(u64::from(old_dl));
                }
            }
        }
        eff_docs = eff_docs.saturating_add(overlay.doc_lengths.len() as u64);
        let ov_len: u64 = overlay
            .doc_lengths
            .iter()
            .map(|(_, &dl)| u64::from(dl))
            .sum();
        eff_total_len = eff_total_len.saturating_add(ov_len);
        Ok((eff_docs, eff_total_len))
    }

    /// Executes an exact 64-bit FTS search returning full `matched: Candidates` + top-K BM25 rows.
    pub fn search(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsSearchResult64> {
        self.search_inner(query, filter, limit, None, true, false, res)
    }

    /// Executes an exact 64-bit FTS search with MVCC / own-write overlay.
    pub fn search_with_overlay(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        affected: &Candidates,
        overlay: &FtsDelta,
        res: &dyn Resources,
    ) -> Result<FtsSearchResult64> {
        self.search_inner(
            query,
            filter,
            limit,
            Some((affected, overlay)),
            true,
            false,
            res,
        )
    }

    /// Executes top-K 64-bit BM25 search without materializing full `matched` bitmap on clean
    /// single-token queries.
    pub fn search_top_k(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult64> {
        let r = self.search_inner(query, filter, limit, None, false, false, res)?;
        Ok((r.total_hits, r.top_docs, r.used_typo_fallback))
    }

    /// Like [`Self::search_top_k`], retaining all documents tying the `limit`-th score.
    pub fn search_top_k_with_ties(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult64> {
        let r = self.search_inner(query, filter, limit, None, false, true, res)?;
        Ok((r.total_hits, r.top_docs, r.used_typo_fallback))
    }

    /// Top-K 64-bit BM25 search with MVCC / own-write overlay.
    pub fn search_top_k_with_overlay(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        affected: &Candidates,
        overlay: &FtsDelta,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult64> {
        let r = self.search_inner(
            query,
            filter,
            limit,
            Some((affected, overlay)),
            false,
            false,
            res,
        )?;
        Ok((r.total_hits, r.top_docs, r.used_typo_fallback))
    }

    /// Top-K-with-ties 64-bit BM25 search with MVCC / own-write overlay.
    pub fn search_top_k_with_ties_overlay(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        affected: &Candidates,
        overlay: &FtsDelta,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult64> {
        let r = self.search_inner(
            query,
            filter,
            limit,
            Some((affected, overlay)),
            false,
            true,
            res,
        )?;
        Ok((r.total_hits, r.top_docs, r.used_typo_fallback))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_inner(
        &self,
        query: &str,
        filter: Option<&Candidates>,
        limit: usize,
        overlay: Option<(&Candidates, &FtsDelta)>,
        need_matched: bool,
        include_ties: bool,
        res: &dyn Resources,
    ) -> Result<FtsSearchResult64> {
        let empty = || FtsSearchResult64 {
            total_hits: 0,
            matched: Candidates::new(),
            top_docs: Vec::new(),
            used_typo_fallback: false,
        };
        if filter.is_some_and(Candidates::is_empty) {
            return Ok(empty());
        }
        let parsed = parse_query(query);
        if parsed.is_empty() {
            return Ok(empty());
        }
        let (doc_count, total_doc_len) = match overlay {
            Some((aff, ov)) => self.overlay_corpus_stats(aff, ov, res)?,
            None => (self.doc_count(), self.total_doc_len()),
        };
        if doc_count == 0 {
            return Ok(empty());
        }

        let mut held = Reservation::new(res);
        let plan = LayerPlan::build(self, overlay, res, &mut held)?;
        let need_title = limit > 0;
        let mut resolved: Vec<ResolvedToken64> =
            Vec::with_capacity(parsed.free_tokens.len() + parsed.phrases.len() * 2);
        let mut used_typo_fallback = false;

        for (tok, explicit_prefix, exact_only) in &parsed.free_tokens {
            res.check_cancel()?;
            let exact = plan.resolve_exact(tok.as_str(), need_title, &mut held)?;
            let mut expanded = Vec::new();
            if !*exact_only {
                let should_prefix = *explicit_prefix || exact.is_none();
                if should_prefix {
                    let prefix_hits = plan.resolve_prefix(
                        tok.as_str(),
                        exact.is_some(),
                        need_title,
                        res,
                        &mut held,
                    )?;
                    for (_, (post, title_post)) in prefix_hits {
                        expanded.push((post, title_post, PREFIX_BOOST));
                    }
                }
                if exact.is_none() && expanded.is_empty() && tok.len() >= 4 {
                    let typos = plan.collect_typos(tok.as_str(), need_title, res, &mut held)?;
                    if !typos.is_empty() {
                        used_typo_fallback = true;
                        for (_, (post, title_post)) in typos {
                            expanded.push((post, title_post, TYPO_BOOST));
                        }
                    }
                }
            }
            let Some(rt) = build_resolved_token64(exact, expanded, &mut held)? else {
                return Ok(empty());
            };
            resolved.push(rt);
        }

        for phrase in &parsed.phrases {
            for term in phrase {
                res.check_cancel()?;
                let Some(exact) = plan.resolve_exact(term.as_str(), need_title, &mut held)? else {
                    return Ok(empty());
                };
                let Some(rt) = build_resolved_token64(Some(exact), Vec::new(), &mut held)? else {
                    return Ok(empty());
                };
                resolved.push(rt);
            }
        }

        resolved.sort_by_key(ResolvedToken64::bitmap_len);

        enum MatchedSet<'a> {
            Borrowed(&'a Candidates),
            Owned(Candidates),
        }
        impl MatchedSet<'_> {
            fn as_ref(&self) -> &Candidates {
                match self {
                    Self::Borrowed(c) => c,
                    Self::Owned(c) => c,
                }
            }
            fn into_owned(self) -> Candidates {
                match self {
                    Self::Borrowed(c) => c.clone(),
                    Self::Owned(c) => c,
                }
            }
        }

        // Compute candidate intersection (avoiding cloning single-token bitmap when `!need_matched`).
        let mut matched_set = if let Some(f) = filter {
            MatchedSet::Owned(intersect_with_filter64(&resolved, f, res, &mut held)?)
        } else if resolved.len() == 1 && parsed.phrases.is_empty() && !need_matched {
            MatchedSet::Borrowed(resolved[0].bitmap.as_ref())
        } else if resolved.len() == 1 {
            let mb =
                usize::try_from(resolved[0].bitmap.as_ref().heap_bytes()).unwrap_or(usize::MAX);
            if mb > 0 {
                held.grow(mb)?;
            }
            MatchedSet::Owned(resolved[0].bitmap.as_ref().clone())
        } else {
            MatchedSet::Owned(intersect_resolved64(&resolved, res, &mut held)?)
        };

        if !parsed.phrases.is_empty() && !matched_set.as_ref().is_empty() {
            let filtered = filter_phrases64(
                &plan,
                matched_set.into_owned(),
                &parsed.phrases,
                res,
                &mut held,
            )?;
            matched_set = MatchedSet::Owned(filtered);
        }

        let total_hits = matched_set.as_ref().len();
        if total_hits == 0 || limit == 0 {
            return Ok(FtsSearchResult64 {
                total_hits,
                matched: if need_matched {
                    matched_set.into_owned()
                } else {
                    Candidates::new()
                },
                top_docs: Vec::new(),
                used_typo_fallback,
            });
        }

        let top_docs = score_top_k64(
            matched_set.as_ref(),
            &resolved,
            doc_count,
            total_doc_len,
            &plan,
            limit,
            include_ties,
            res,
        )?;

        Ok(FtsSearchResult64 {
            total_hits,
            matched: if need_matched {
                matched_set.into_owned()
            } else {
                Candidates::new()
            },
            top_docs,
            used_typo_fallback,
        })
    }
}

fn build_resolved_token64(
    exact: Option<PostingPair64>,
    expanded: Vec<(Arc<PostingList64>, Option<Arc<PostingList64>>, f32)>,
    held: &mut Reservation<'_>,
) -> Result<Option<ResolvedToken64>> {
    if expanded.is_empty() {
        let Some((all, title)) = exact else {
            return Ok(None);
        };
        if all.bm.is_empty() {
            return Ok(None);
        }
        let bitmap = Arc::clone(&all.bm);
        return Ok(Some(ResolvedToken64 {
            bitmap,
            exact: Some((all, title)),
            expanded,
        }));
    }
    let mut charged = 0usize;
    let mut union_bm = match &exact {
        Some((all, _)) => {
            let b = usize::try_from(all.bm.as_ref().heap_bytes()).unwrap_or(usize::MAX);
            if b > 0 {
                held.grow(b)?;
                charged = b;
            }
            all.bm.as_ref().clone()
        }
        None => Candidates::new(),
    };
    for (p, _, _) in &expanded {
        let add_est = usize::try_from(p.bm.as_ref().heap_bytes()).unwrap_or(usize::MAX);
        if add_est > 0 {
            held.grow(add_est)?;
            charged = charged.saturating_add(add_est);
        }
        union_bm.or_assign(p.bm.as_ref());
        let actual = usize::try_from(union_bm.heap_bytes()).unwrap_or(usize::MAX);
        if actual < charged {
            held.shrink(charged - actual);
            charged = actual;
        } else if actual > charged {
            held.grow(actual - charged)?;
            charged = actual;
        }
    }
    if union_bm.is_empty() {
        if charged > 0 {
            held.shrink(charged);
        }
        return Ok(None);
    }
    Ok(Some(ResolvedToken64 {
        bitmap: Arc::new(union_bm),
        exact,
        expanded,
    }))
}

fn intersect_resolved64(
    resolved: &[ResolvedToken64],
    res: &dyn Resources,
    held: &mut Reservation<'_>,
) -> Result<Candidates> {
    debug_assert!(!resolved.is_empty());
    let mut charged =
        usize::try_from(resolved[0].bitmap.as_ref().heap_bytes()).unwrap_or(usize::MAX);
    if charged > 0 {
        held.grow(charged)?;
    }
    let mut acc = resolved[0].bitmap.as_ref().clone();
    for rt in resolved.iter().skip(1) {
        res.check_cancel()?;
        if acc.is_empty() {
            break;
        }
        let next = acc.and(rt.bitmap.as_ref());
        let next_b = usize::try_from(next.heap_bytes()).unwrap_or(usize::MAX);
        if next_b > charged {
            held.grow(next_b - charged)?;
        } else if next_b < charged {
            held.shrink(charged - next_b);
        }
        charged = next_b;
        acc = next;
    }
    Ok(acc)
}

fn intersect_with_filter64(
    resolved: &[ResolvedToken64],
    filter: &Candidates,
    res: &dyn Resources,
    held: &mut Reservation<'_>,
) -> Result<Candidates> {
    let mut charged;
    let mut a = if filter.len() <= resolved[0].bitmap_len() {
        charged = usize::try_from(filter.heap_bytes()).unwrap_or(usize::MAX);
        if charged > 0 {
            held.grow(charged)?;
        }
        filter.clone()
    } else {
        let est = usize::try_from(
            resolved[0]
                .bitmap
                .as_ref()
                .heap_bytes()
                .min(filter.heap_bytes()),
        )
        .unwrap_or(usize::MAX);
        if est > 0 {
            held.grow(est)?;
        }
        let out = resolved[0].bitmap.as_ref().and(filter);
        let actual = usize::try_from(out.heap_bytes()).unwrap_or(usize::MAX);
        if actual > est {
            held.grow(actual - est)?;
        } else if actual < est {
            held.shrink(est - actual);
        }
        charged = actual;
        out
    };
    let skip = usize::from(filter.len() > resolved[0].bitmap_len());
    for rt in resolved.iter().skip(skip) {
        res.check_cancel()?;
        if a.is_empty() {
            break;
        }
        let next = a.and(rt.bitmap.as_ref());
        let next_b = usize::try_from(next.heap_bytes()).unwrap_or(usize::MAX);
        if next_b > charged {
            held.grow(next_b - charged)?;
        } else if next_b < charged {
            held.shrink(charged - next_b);
        }
        charged = next_b;
        a = next;
    }
    Ok(a)
}

fn filter_phrases64(
    plan: &LayerPlan<'_>,
    mut matched: Candidates,
    phrases: &[Vec<String>],
    res: &dyn Resources,
    held: &mut Reservation<'_>,
) -> Result<Candidates> {
    let mut pos_cache: HashMap<&str, Arc<PositionList64>> = HashMap::new();
    let mut matched_bytes = usize::try_from(matched.heap_bytes()).unwrap_or(usize::MAX);
    for phrase in phrases {
        if matched.is_empty() {
            break;
        }
        for term in phrase {
            if !pos_cache.contains_key(term.as_str()) {
                let Some(pl) = plan.resolve_positions(term.as_str(), held)? else {
                    if matched_bytes > 0 {
                        held.shrink(matched_bytes);
                    }
                    return Ok(Candidates::new());
                };
                pos_cache.insert(term.as_str(), pl);
            }
        }
        let lists: Vec<&PositionList64> = phrase
            .iter()
            .map(|t| pos_cache[t.as_str()].as_ref())
            .collect();
        let mut next = Candidates::new();
        let mut next_bytes = 0usize;
        for (idx, doc_id) in matched.iter().enumerate() {
            if (idx & 0x3f) == 0 {
                res.check_cancel()?;
                let cur = usize::try_from(next.heap_bytes()).unwrap_or(usize::MAX);
                if cur > next_bytes {
                    held.grow(cur - next_bytes)?;
                    next_bytes = cur;
                }
            }
            if doc_matches_phrase64(doc_id, &lists) {
                next.insert(doc_id);
            }
        }
        let final_next = usize::try_from(next.heap_bytes()).unwrap_or(usize::MAX);
        if final_next > next_bytes {
            held.grow(final_next - next_bytes)?;
            next_bytes = final_next;
        }
        drop(matched);
        if matched_bytes > 0 {
            held.shrink(matched_bytes);
        }
        matched = next;
        matched_bytes = next_bytes;
    }
    Ok(matched)
}

fn doc_matches_phrase64(doc_id: u64, lists: &[&PositionList64]) -> bool {
    if lists.len() < 2 {
        return true;
    }
    let first_positions = lists[0].positions_of(doc_id);
    if first_positions.is_empty() {
        return false;
    }
    let mut rest: Vec<&[u32]> = Vec::with_capacity(lists.len() - 1);
    for l in &lists[1..] {
        let p = l.positions_of(doc_id);
        if p.is_empty() {
            return false;
        }
        rest.push(p);
    }
    'outer: for &start_pos in first_positions {
        for (step, positions) in rest.iter().enumerate() {
            let Some(target) = start_pos.checked_add((step + 1) as u32) else {
                continue 'outer;
            };
            if positions.binary_search(&target).is_err() {
                continue 'outer;
            }
        }
        return true;
    }
    false
}

#[derive(Clone, Copy)]
struct ScoredDoc64 {
    score: f32,
    doc_id: u64,
}

impl PartialEq for ScoredDoc64 {
    fn eq(&self, other: &Self) -> bool {
        self.doc_id == other.doc_id && self.score.to_bits() == other.score.to_bits()
    }
}

impl Eq for ScoredDoc64 {}

// Min-heap: smallest score (and largest doc_id on tie) at top so popping trims worst entry.
impl Ord for ScoredDoc64 {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.doc_id.cmp(&other.doc_id))
    }
}

impl PartialOrd for ScoredDoc64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn bm25_norm(dl: u16, avgdl: f32) -> f32 {
    BM25_K1 * (1.0 - BM25_B + BM25_B * f32::from(dl.max(1)) / avgdl)
}

#[inline]
fn bm25_term_with_norm(idf: f32, tf_weight: f32, norm: f32) -> f32 {
    (idf * (BM25_K1 + 1.0)) / (1.0 + norm / tf_weight)
}

#[inline]
fn bm25_term(idf: f32, tf_weight: f32, dl: u16, avgdl: f32) -> f32 {
    bm25_term_with_norm(idf, tf_weight, bm25_norm(dl, avgdl))
}

#[inline]
fn weighted_tf(tf_all: u16, tf_title: u16) -> f32 {
    (u32::from(tf_all) + u32::from(tf_title)) as f32
}

// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
struct TokenScorer64<'a> {
    idf: f32,
    exact: Option<(&'a PostingList64, Option<&'a PostingList64>)>,
    expanded: Vec<(&'a PostingList64, Option<&'a PostingList64>, f32)>,
    max_tf_weight: f32,
}

impl<'a> TokenScorer64<'a> {
    fn new(rt: &'a ResolvedToken64, n_docs: f32) -> Self {
        let df = rt.bitmap.len() as f32;
        let idf = (((n_docs - df + 0.5) / (df + 0.5)) + 1.0).ln().max(0.0);
        let exact = rt.exact.as_ref().map(|(a, t)| (a.as_ref(), t.as_deref()));
        let mut max_tf_weight = exact.map_or(0.0f32, |(a, t)| {
            weighted_tf(a.max_tf.max(1), t.map_or(0, |tp| tp.max_tf))
        });
        let expanded: Vec<_> = rt
            .expanded
            .iter()
            .map(|(a, t, b)| {
                let w = weighted_tf(a.max_tf.max(1), t.as_deref().map_or(0, |tp| tp.max_tf)) * *b;
                if w > max_tf_weight {
                    max_tf_weight = w;
                }
                (a.as_ref(), t.as_deref(), *b)
            })
            .collect();
        Self {
            idf,
            exact,
            expanded,
            max_tf_weight,
        }
    }

    #[inline]
    fn score_doc(&self, doc_id: u64, norm: f32) -> f32 {
        let mut tf_weight = 0.0f32;
        if let Some((all, title)) = self.exact {
            let tf_all = all.tf_of(doc_id);
            if tf_all > 0 {
                let tf_title = title.map_or(0, |tp| tp.tf_of(doc_id));
                tf_weight = weighted_tf(tf_all, tf_title);
            }
        }
        if tf_weight == 0.0 {
            for &(exp_all, exp_title, mult) in &self.expanded {
                let tf_all = exp_all.tf_of(doc_id);
                if tf_all > 0 {
                    let tf_title = exp_title.map_or(0, |tp| tp.tf_of(doc_id));
                    let w = weighted_tf(tf_all, tf_title) * mult;
                    if w > tf_weight {
                        tf_weight = w;
                    }
                }
            }
        }
        if tf_weight > 0.0 {
            bm25_term_with_norm(self.idf, tf_weight, norm)
        } else {
            0.0
        }
    }

    #[inline]
    fn upper_bound(&self, min_dl: u16, avgdl: f32) -> f32 {
        if self.max_tf_weight > 0.0 {
            bm25_term(self.idf, self.max_tf_weight, min_dl, avgdl)
        } else {
            0.0
        }
    }
}

/// Bit-exact largest `dl` (`0..=u16::MAX`) such that `bm25_term(idf, tf_weight, dl, avgdl) >=
/// threshold`. Returns `0` when even `dl = 1` cannot reach `threshold`.
fn max_competitive_dl(idf: f32, tf_weight: f32, avgdl: f32, threshold: f32) -> u16 {
    if threshold <= 0.0 {
        return u16::MAX;
    }
    if bm25_term(idf, tf_weight, 1, avgdl) < threshold {
        return 0;
    }
    if bm25_term(idf, tf_weight, u16::MAX, avgdl) >= threshold {
        return u16::MAX;
    }
    let ratio = idf * (tf_weight * (BM25_K1 + 1.0)) / threshold - tf_weight;
    let est = ((ratio / BM25_K1 - (1.0 - BM25_B)) * avgdl / BM25_B).ceil();
    let mut dl_cap = if !est.is_finite() || est <= 1.0 {
        1u16
    } else if est >= f32::from(u16::MAX) {
        u16::MAX
    } else {
        est as u16
    };
    while dl_cap < u16::MAX && bm25_term(idf, tf_weight, dl_cap + 1, avgdl) >= threshold {
        dl_cap += 1;
    }
    while dl_cap > 0 && bm25_term(idf, tf_weight, dl_cap, avgdl) < threshold {
        dl_cap -= 1;
    }
    dl_cap
}

/// Forward-advancing cursor over a sorted `extra_tf: &[(u64, u16)]` slice for O(1)-amortized
/// block slicing and sorted containment checks.
struct ExtraTfCursor64<'a> {
    slice: &'a [(u64, u16)],
    idx: usize,
}

impl<'a> ExtraTfCursor64<'a> {
    #[inline]
    fn new(slice: &'a [(u64, u16)]) -> Self {
        Self { slice, idx: 0 }
    }

    #[inline]
    fn advance_to(&mut self, target: u64) {
        let len = self.slice.len();
        if self.idx >= len || self.slice[self.idx].0 >= target {
            return;
        }
        let mut step = 1usize;
        let mut hi = self.idx + step;
        while hi < len && self.slice[hi].0 < target {
            self.idx = hi;
            step <<= 1;
            hi = self.idx.saturating_add(step);
        }
        let end = hi.min(len);
        let rel = self.slice[self.idx..end].partition_point(|&(d, _)| d < target);
        self.idx += rel;
    }

    #[inline]
    fn contains_sorted(&mut self, target: u64) -> bool {
        self.advance_to(target);
        self.idx < self.slice.len() && self.slice[self.idx].0 == target
    }

    #[inline]
    fn block_slice(&mut self, start_id: u64, end_incl: u64) -> (&'a [(u64, u16)], u16) {
        self.advance_to(start_id);
        let start = self.idx;
        let mut end = start;
        let mut max_tf = 0u16;
        while end < self.slice.len() {
            let (d, tf) = self.slice[end];
            if d > end_incl {
                break;
            }
            if tf > max_tf {
                max_tf = tf;
            }
            end += 1;
        }
        (&self.slice[start..end], max_tf)
    }
}

#[inline]
fn lookup_tf_in_slice64(slice: &[(u64, u16)], doc_id: u64) -> u16 {
    if slice.is_empty() {
        return 1;
    }
    match slice.binary_search_by_key(&doc_id, |&(d, _)| d) {
        Ok(i) => slice[i].1,
        Err(_) => 1,
    }
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct TopKState<'a> {
    heap: BinaryHeap<ScoredDoc64>,
    ties: Vec<ScoredDoc64>,
    ties_bytes: usize,
    tie_score_bits: u32,
    limit: usize,
    include_ties: bool,
    held: Reservation<'a>,
}

impl<'a> TopKState<'a> {
    fn new(limit: usize, include_ties: bool, res: &'a dyn Resources) -> Self {
        Self {
            heap: BinaryHeap::with_capacity(limit.min(1024).saturating_add(1)),
            ties: Vec::new(),
            ties_bytes: 0,
            tie_score_bits: 0,
            limit,
            include_ties,
            held: Reservation::new(res),
        }
    }

    #[inline]
    fn clear_ties(&mut self) {
        if !self.ties.is_empty() {
            self.ties.clear();
            self.held.shrink(self.ties_bytes);
            self.ties_bytes = 0;
        }
    }

    #[inline]
    fn push_tie(&mut self, item: ScoredDoc64) -> Result<()> {
        let delta = std::mem::size_of::<ScoredDoc64>();
        self.held.grow(delta)?;
        self.ties_bytes = self.ties_bytes.saturating_add(delta);
        self.ties.push(item);
        Ok(())
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.heap.len() == self.limit
    }

    #[inline]
    fn floor(&self) -> Option<ScoredDoc64> {
        if self.heap.len() == self.limit {
            self.heap.peek().copied()
        } else {
            None
        }
    }

    #[inline]
    fn can_prune(&self, upper: f32, first_doc: u64) -> bool {
        let Some(floor) = self.floor() else {
            return false;
        };
        if self.include_ties {
            upper < floor.score
        } else {
            upper < floor.score
                || (upper.to_bits() == floor.score.to_bits() && first_doc >= floor.doc_id)
        }
    }

    /// Inserts `(doc_id, score)` if competitive; returns `true` if heap size or floor score may
    /// have changed (so cached `dl_cap` should be recomputed).
    #[inline]
    fn push(&mut self, doc_id: u64, score: f32) -> Result<bool> {
        if self.heap.len() < self.limit {
            self.held.grow(std::mem::size_of::<ScoredDoc64>())?;
            self.heap.push(ScoredDoc64 { score, doc_id });
            if self.include_ties && self.heap.len() == self.limit {
                self.tie_score_bits = self.heap.peek().expect("non-empty").score.to_bits();
                self.clear_ties();
            }
            return Ok(true);
        }
        let worst = *self.heap.peek().expect("heap full");
        let cmp = score
            .total_cmp(&worst.score)
            .then_with(|| worst.doc_id.cmp(&doc_id));
        if cmp == Ordering::Greater {
            let popped = self.heap.pop().expect("heap full");
            self.heap.push(ScoredDoc64 { score, doc_id });
            if self.include_ties {
                let new_floor = self.heap.peek().expect("heap full").score.to_bits();
                if new_floor == popped.score.to_bits() {
                    if self.tie_score_bits != new_floor {
                        self.clear_ties();
                        self.tie_score_bits = new_floor;
                    }
                    self.push_tie(popped)?;
                } else {
                    self.clear_ties();
                    self.tie_score_bits = new_floor;
                }
            }
            Ok(true)
        } else {
            if self.include_ties && score.to_bits() == worst.score.to_bits() {
                if self.tie_score_bits != worst.score.to_bits() {
                    self.clear_ties();
                    self.tie_score_bits = worst.score.to_bits();
                }
                self.push_tie(ScoredDoc64 { score, doc_id })?;
            }
            Ok(false)
        }
    }

    fn finish(self) -> Vec<(u64, f32)> {
        finalize_scored_heap(self.heap, self.ties, self.include_ties)
    }
}

/// Advances `iter` inside roaring chunk `hi` so the next yielded value has full 64-bit `doc_id >=
/// target_doc` (returns `None` if `target_doc` lies past this 16-bit chunk).
#[inline]
fn advance_chunk_iter(
    iter: &mut roaring::bitmap::Iter<'_>,
    hi: u64,
    target_doc: u64,
) -> Option<u32> {
    if (target_doc >> 16) > hi {
        return None;
    }
    iter.advance_to((target_doc & 0xffff) as u32);
    iter.next()
}

/// Scores a single constant-`tf_weight` candidate bitmap on a clean base segment using exact
/// 4,096-doc and 128-doc block skipping via `max_competitive_dl` and `roaring::Iter::advance_to`.
#[allow(clippy::too_many_arguments)]
fn score_single_tier64(
    tier_bm: &Candidates,
    skip_extra: &[(u64, u16)],
    idf: f32,
    tf_weight: f32,
    avgdl: f32,
    base: &FtsSegmentReader,
    global_min_dl: u16,
    top: &mut TopKState<'_>,
    res: &dyn Resources,
) -> Result<()> {
    if tier_bm.is_empty() {
        return Ok(());
    }
    let dir = &base.meta().doc_len_dir;
    if dir.is_empty() {
        return Ok(());
    }
    let mut dl_cap: u16 = if let Some(floor) = top.floor() {
        if bm25_term(idf, tf_weight, global_min_dl, avgdl) < floor.score {
            return Ok(());
        }
        let cap = max_competitive_dl(idf, tf_weight, avgdl, floor.score);
        if cap < global_min_dl {
            return Ok(());
        }
        cap
    } else {
        u16::MAX
    };

    let mut skip_cur = ExtraTfCursor64::new(skip_extra);
    let has_skip = !skip_extra.is_empty();
    let mut block_idx = 0usize;
    let mut cached_blk: Option<(usize, Arc<DocLenBlock>)> = None;
    let mut checked = 0usize;

    for (hi, rb) in tier_bm.chunks() {
        let chunk_base = hi << 16;
        let mut iter = rb.iter();
        let mut pending = iter.next();
        while let Some(lo) = pending {
            checked += 1;
            if (checked & 0xff) == 0 {
                res.check_cancel()?;
            }
            let doc_id = chunk_base | u64::from(lo);
            while block_idx < dir.len() && dir[block_idx].last_doc_id < doc_id {
                block_idx += 1;
            }
            if block_idx >= dir.len() {
                return Ok(());
            }
            let dref = &dir[block_idx];
            if doc_id < dref.first_doc_id {
                pending = advance_chunk_iter(&mut iter, hi, dref.first_doc_id);
                continue;
            }
            let end_id = dref.last_doc_id;
            // 4,096-doc block prune BEFORE touching `BlockCache`.
            if let Some(floor) = top.floor() {
                let bmin = dref.min_dl.max(1);
                let skip = bmin > dl_cap
                    || (!top.include_ties
                        && bmin == dl_cap
                        && bm25_term(idf, tf_weight, bmin, avgdl).to_bits()
                            == floor.score.to_bits()
                        && doc_id >= floor.doc_id);
                if skip {
                    block_idx += 1;
                    let next_target = end_id.saturating_add(1);
                    pending = advance_chunk_iter(&mut iter, hi, next_target);
                    continue;
                }
            }

            let blk = match &cached_blk {
                Some((idx, b)) if *idx == block_idx => Arc::clone(b),
                _ => {
                    let b = base.read_doc_len_block(block_idx)?;
                    cached_blk = Some((block_idx, Arc::clone(&b)));
                    b
                }
            };

            match blk.as_ref() {
                DocLenBlock::Dense {
                    first_doc_id,
                    lengths,
                    sub_min_dl,
                } => {
                    let mut cur_lo = Some(lo);
                    pending = None;
                    while let Some(nlo) = cur_lo {
                        let d = chunk_base | u64::from(nlo);
                        if d > end_id {
                            pending = Some(nlo);
                            break;
                        }
                        let rel = (d - *first_doc_id) as usize;
                        let sub = rel >> WAND_BLOCK_SHIFT;
                        let sub_last = first_doc_id
                            .saturating_add((((sub + 1) << WAND_BLOCK_SHIFT) - 1) as u64)
                            .min(end_id);
                        // 128-doc sub-block prune.
                        let mut eff_cap = dl_cap;
                        if let Some(floor) = top.floor() {
                            if !top.include_ties
                                && dl_cap > 0
                                && d >= floor.doc_id
                                && bm25_term(idf, tf_weight, dl_cap, avgdl).to_bits()
                                    == floor.score.to_bits()
                            {
                                eff_cap = dl_cap - 1;
                            }
                            let sm = sub_min_dl.get(sub).copied().unwrap_or(1).max(1);
                            if sm > eff_cap {
                                cur_lo = sub_last
                                    .checked_add(1)
                                    .and_then(|next| advance_chunk_iter(&mut iter, hi, next));
                                continue;
                            }
                        }

                        // Score docs inside this 128-doc sub-block.
                        let mut sub_lo = Some(nlo);
                        cur_lo = None;
                        while let Some(slo) = sub_lo {
                            let sd = chunk_base | u64::from(slo);
                            if sd > sub_last {
                                cur_lo = Some(slo);
                                break;
                            }
                            checked += 1;
                            if (checked & 0x3ff) == 0 {
                                res.check_cancel()?;
                            }
                            if has_skip && skip_cur.contains_sorted(sd) {
                                sub_lo = iter.next();
                                continue;
                            }
                            let srel = (sd - *first_doc_id) as usize;
                            let dl = lengths[srel].max(1);
                            if !top.is_full() || dl <= eff_cap {
                                let score = bm25_term(idf, tf_weight, dl, avgdl);
                                if top.push(sd, score)?
                                    && let Some(floor) = top.floor()
                                {
                                    dl_cap = max_competitive_dl(idf, tf_weight, avgdl, floor.score);
                                    if dl_cap < global_min_dl {
                                        return Ok(());
                                    }
                                    eff_cap = if !top.include_ties
                                        && dl_cap > 0
                                        && sd >= floor.doc_id
                                        && bm25_term(idf, tf_weight, dl_cap, avgdl).to_bits()
                                            == floor.score.to_bits()
                                    {
                                        dl_cap - 1
                                    } else {
                                        dl_cap
                                    };
                                }
                            }
                            sub_lo = iter.next();
                        }
                    }
                }
                DocLenBlock::Sparse { .. } => {
                    let mut cur_lo = Some(lo);
                    pending = None;
                    while let Some(nlo) = cur_lo {
                        let d = chunk_base | u64::from(nlo);
                        if d > end_id {
                            pending = Some(nlo);
                            break;
                        }
                        checked += 1;
                        if (checked & 0x3ff) == 0 {
                            res.check_cancel()?;
                        }
                        if has_skip && skip_cur.contains_sorted(d) {
                            cur_lo = iter.next();
                            continue;
                        }
                        let dl = blk.get(d).unwrap_or(1).max(1);
                        if !top.is_full() || dl <= dl_cap {
                            let score = bm25_term(idf, tf_weight, dl, avgdl);
                            if top.push(d, score)?
                                && let Some(floor) = top.floor()
                            {
                                dl_cap = max_competitive_dl(idf, tf_weight, avgdl, floor.score);
                                if dl_cap < global_min_dl {
                                    return Ok(());
                                }
                            }
                        }
                        cur_lo = iter.next();
                    }
                }
            }
        }
    }
    Ok(())
}

/// Scores docs with `tf_all >= 2` (from `all_pl.extra_tf`) on a clean base segment, scaled by
/// `mult` (`1.0` for exact, `PREFIX_BOOST` / `TYPO_BOOST` for single-term expansions).
#[allow(clippy::too_many_arguments)]
fn score_exact_high_tf64(
    matched: &Candidates,
    all_pl: &PostingList64,
    title_pl: Option<&PostingList64>,
    idf: f32,
    mult: f32,
    avgdl: f32,
    base: &FtsSegmentReader,
    top: &mut TopKState<'_>,
    res: &dyn Resources,
) -> Result<()> {
    let extra = all_pl.extra_tf.as_slice();
    if extra.is_empty() {
        return Ok(());
    }
    let dir = &base.meta().doc_len_dir;
    if dir.is_empty() {
        return Ok(());
    }
    let title_same_as_all = title_pl.is_some_and(|t| {
        Arc::ptr_eq(&t.bm, &all_pl.bm) && Arc::ptr_eq(&t.extra_tf, &all_pl.extra_tf)
    });
    let mut block_idx = 0usize;
    let mut cached_blk: Option<(usize, Arc<DocLenBlock>)> = None;
    let mut idx = 0usize;
    while idx < extra.len() {
        res.check_cancel()?;
        let first_doc = extra[idx].0;
        while block_idx < dir.len() && dir[block_idx].last_doc_id < first_doc {
            block_idx += 1;
        }
        if block_idx >= dir.len() {
            break;
        }
        let dref = &dir[block_idx];
        let end_id = dref.last_doc_id;
        let mut end = idx;
        let mut block_max_all = 0u16;
        while end < extra.len() && extra[end].0 <= end_id {
            if extra[end].1 > block_max_all {
                block_max_all = extra[end].1;
            }
            end += 1;
        }
        if end == idx {
            idx += 1;
            continue;
        }
        if top.is_full() {
            let max_title = if title_pl.is_some() { block_max_all } else { 0 };
            let ub = bm25_term(
                idf,
                weighted_tf(block_max_all, max_title) * mult,
                dref.min_dl.max(1),
                avgdl,
            );
            if top.can_prune(ub, first_doc) {
                idx = end;
                continue;
            }
        }
        let blk = match &cached_blk {
            Some((i, b)) if *i == block_idx => Arc::clone(b),
            _ => {
                let b = base.read_doc_len_block(block_idx)?;
                cached_blk = Some((block_idx, Arc::clone(&b)));
                b
            }
        };
        for (step, &(doc_id, tf_all)) in extra[idx..end].iter().enumerate() {
            if (step & 0x3ff) == 0 {
                res.check_cancel()?;
            }
            if !matched.contains(doc_id) {
                continue;
            }
            let tf_title = if title_same_as_all {
                tf_all
            } else {
                title_pl.map_or(0, |tp| tp.tf_of(doc_id))
            };
            let dl = blk.get(doc_id).unwrap_or(1).max(1);
            let score = bm25_term(idf, weighted_tf(tf_all, tf_title) * mult, dl, avgdl);
            top.push(doc_id, score)?;
        }
        idx = end;
    }
    Ok(())
}

/// Scores the title (`2.0 * mult`) and body (`1.0 * mult`) `tf == 1` tiers for a candidate set
/// `docs`, metering every temporary `Candidates` intersection/difference against `res`.
#[allow(clippy::too_many_arguments)]
fn score_title_body_tiers64(
    docs: &Candidates,
    title_pl: Option<&Arc<PostingList64>>,
    title_same_as_all: bool,
    skip_extra: &[(u64, u16)],
    idf: f32,
    mult: f32,
    avgdl: f32,
    base: &FtsSegmentReader,
    gmin: u16,
    top: &mut TopKState<'_>,
    res: &dyn Resources,
) -> Result<()> {
    let can_compete = |top: &TopKState<'_>, tf_weight: f32| -> bool {
        let Some(floor) = top.floor() else {
            return true;
        };
        bm25_term(idf, tf_weight, gmin, avgdl) >= floor.score
    };
    if title_same_as_all {
        if can_compete(top, 2.0 * mult) {
            score_single_tier64(
                docs,
                skip_extra,
                idf,
                2.0 * mult,
                avgdl,
                base,
                gmin,
                top,
                res,
            )?;
        }
        return Ok(());
    }
    let Some(tp) = title_pl else {
        if can_compete(top, mult) {
            score_single_tier64(docs, skip_extra, idf, mult, avgdl, base, gmin, top, res)?;
        }
        return Ok(());
    };
    let mut title_guard = Reservation::new(res);
    let mut title_bm = None;
    if can_compete(top, 2.0 * mult) {
        let et = docs.and(tp.bm.as_ref());
        let bytes = usize::try_from(et.heap_bytes()).unwrap_or(usize::MAX);
        if bytes > 0 {
            title_guard.grow(bytes)?;
        }
        score_single_tier64(
            &et,
            skip_extra,
            idf,
            2.0 * mult,
            avgdl,
            base,
            gmin,
            top,
            res,
        )?;
        title_bm = Some(et);
    }
    if can_compete(top, mult) {
        let mut body_guard = Reservation::new(res);
        let body = match &title_bm {
            Some(et) => docs.and_not(et),
            None => docs.and_not(tp.bm.as_ref()),
        };
        drop(title_bm);
        drop(title_guard);
        let bytes = usize::try_from(body.heap_bytes()).unwrap_or(usize::MAX);
        if bytes > 0 {
            body_guard.grow(bytes)?;
        }
        score_single_tier64(&body, skip_extra, idf, mult, avgdl, base, gmin, top, res)?;
    }
    Ok(())
}

/// Exact tiered Block-Max WAND scorer for single-token queries on a clean base segment.
#[allow(clippy::too_many_arguments)]
fn score_single_token64(
    matched: &Candidates,
    rt: &ResolvedToken64,
    n_docs: f32,
    avgdl: f32,
    base: &FtsSegmentReader,
    limit: usize,
    include_ties: bool,
    res: &dyn Resources,
) -> Result<Vec<(u64, f32)>> {
    let df = rt.bitmap.len() as f32;
    let idf = (((n_docs - df + 0.5) / (df + 0.5)) + 1.0).ln().max(0.0);
    let gmin = base.meta().global_min_dl.max(1);
    let mut top = TopKState::new(limit, include_ties, res);

    let can_tier_compete = |top: &TopKState<'_>, tf_weight: f32| -> bool {
        let Some(floor) = top.floor() else {
            return true;
        };
        bm25_term(idf, tf_weight, gmin, avgdl) >= floor.score
    };

    // 1. Exact matches: Stage A (`extra_tf`, tf >= 2) -> Stage B (title tf == 1, w=2.0) ->
    //    Stage C (body tf == 1, w=1.0). When Stage A/B fill top-K above the max possible w=1.0
    //    score, Stage C is skipped in O(1) without touching the broad posting list.
    if let Some((exact_all, exact_title)) = &rt.exact {
        let skip_extra = exact_all.extra_tf.as_slice();
        if !skip_extra.is_empty() {
            score_exact_high_tf64(
                matched,
                exact_all,
                exact_title.as_deref(),
                idf,
                1.0,
                avgdl,
                base,
                &mut top,
                res,
            )?;
        }
        let title_same_as_all = exact_title.as_ref().is_some_and(|t| {
            Arc::ptr_eq(&t.bm, &exact_all.bm) && Arc::ptr_eq(&t.extra_tf, &exact_all.extra_tf)
        });
        let matched_is_exact = rt.expanded.is_empty();
        if matched_is_exact {
            score_title_body_tiers64(
                matched,
                exact_title.as_ref(),
                title_same_as_all,
                skip_extra,
                idf,
                1.0,
                avgdl,
                base,
                gmin,
                &mut top,
                res,
            )?;
        } else if can_tier_compete(&top, if exact_title.is_some() { 2.0 } else { 1.0 }) {
            let mut exact_guard = Reservation::new(res);
            let exact_matched = matched.and(exact_all.bm.as_ref());
            let bytes = usize::try_from(exact_matched.heap_bytes()).unwrap_or(usize::MAX);
            if bytes > 0 {
                exact_guard.grow(bytes)?;
            }
            if !exact_matched.is_empty() {
                score_title_body_tiers64(
                    &exact_matched,
                    exact_title.as_ref(),
                    title_same_as_all,
                    skip_extra,
                    idf,
                    1.0,
                    avgdl,
                    base,
                    gmin,
                    &mut top,
                    res,
                )?;
            }
        }
    }

    // 2. Expanded matches (prefix `0.75` or typo `0.55`).
    if !rt.expanded.is_empty() {
        let max_exp_tf = rt
            .expanded
            .iter()
            .map(|(all_pl, title_pl, mult)| {
                let t_max = title_pl.as_deref().map_or(0, |t| t.max_tf);
                weighted_tf(all_pl.max_tf.max(1), t_max) * *mult
            })
            .fold(0.0f32, f32::max);

        if can_tier_compete(&top, max_exp_tf) {
            let mut non_exact_guard = Reservation::new(res);
            let non_exact_owned;
            let non_exact: &Candidates = if let Some((exact_all, _)) = &rt.exact {
                non_exact_owned = matched.and_not(exact_all.bm.as_ref());
                let bytes = usize::try_from(non_exact_owned.heap_bytes()).unwrap_or(usize::MAX);
                if bytes > 0 {
                    non_exact_guard.grow(bytes)?;
                }
                &non_exact_owned
            } else {
                matched
            };
            if !non_exact.is_empty() {
                if rt.expanded.len() == 1 {
                    let (exp_all, exp_title, mult) = &rt.expanded[0];
                    let skip_extra = exp_all.extra_tf.as_slice();
                    if !skip_extra.is_empty() {
                        score_exact_high_tf64(
                            non_exact,
                            exp_all,
                            exp_title.as_deref(),
                            idf,
                            *mult,
                            avgdl,
                            base,
                            &mut top,
                            res,
                        )?;
                    }
                    let title_same_as_all = exp_title.as_ref().is_some_and(|t| {
                        Arc::ptr_eq(&t.bm, &exp_all.bm)
                            && Arc::ptr_eq(&t.extra_tf, &exp_all.extra_tf)
                    });
                    score_title_body_tiers64(
                        non_exact,
                        exp_title.as_ref(),
                        title_same_as_all,
                        skip_extra,
                        idf,
                        *mult,
                        avgdl,
                        base,
                        gmin,
                        &mut top,
                        res,
                    )?;
                } else {
                    let all_tf_one = rt.expanded.iter().all(|(a, _, _)| a.max_tf <= 1);
                    let first_mult = rt.expanded[0].2;
                    let uniform_mult = rt
                        .expanded
                        .iter()
                        .all(|(_, _, m)| m.to_bits() == first_mult.to_bits());
                    let any_exp_title = rt.expanded.iter().any(|(_, tb, _)| tb.is_some());

                    if all_tf_one && uniform_mult {
                        let mut exp_title_guard = Reservation::new(res);
                        let mut exp_title_charged = 0usize;
                        let mut exp_title = Candidates::new();
                        if any_exp_title && can_tier_compete(&top, 2.0 * first_mult) {
                            for (step, (_, tb, _)) in rt.expanded.iter().enumerate() {
                                if (step & 0xff) == 0 {
                                    res.check_cancel()?;
                                }
                                if let Some(t) = tb {
                                    exp_title.or_assign(t.bm.as_ref());
                                    let now = usize::try_from(exp_title.heap_bytes())
                                        .unwrap_or(usize::MAX);
                                    if now > exp_title_charged {
                                        exp_title_guard.grow(now - exp_title_charged)?;
                                        exp_title_charged = now;
                                    }
                                }
                            }
                            exp_title = exp_title.and(non_exact);
                            let now = usize::try_from(exp_title.heap_bytes()).unwrap_or(usize::MAX);
                            if now > exp_title_charged {
                                exp_title_guard.grow(now - exp_title_charged)?;
                            } else if exp_title_charged > now {
                                exp_title_guard.shrink(exp_title_charged - now);
                            }
                            score_single_tier64(
                                &exp_title,
                                &[],
                                idf,
                                2.0 * first_mult,
                                avgdl,
                                base,
                                gmin,
                                &mut top,
                                res,
                            )?;
                        }
                        if can_tier_compete(&top, first_mult) {
                            if exp_title.is_empty() && !any_exp_title {
                                score_single_tier64(
                                    non_exact,
                                    &[],
                                    idf,
                                    first_mult,
                                    avgdl,
                                    base,
                                    gmin,
                                    &mut top,
                                    res,
                                )?;
                            } else {
                                let mut body_guard = Reservation::new(res);
                                let exp_body = non_exact.and_not(&exp_title);
                                drop(exp_title);
                                drop(exp_title_guard);
                                let bytes =
                                    usize::try_from(exp_body.heap_bytes()).unwrap_or(usize::MAX);
                                if bytes > 0 {
                                    body_guard.grow(bytes)?;
                                }
                                score_single_tier64(
                                    &exp_body,
                                    &[],
                                    idf,
                                    first_mult,
                                    avgdl,
                                    base,
                                    gmin,
                                    &mut top,
                                    res,
                                )?;
                            }
                        }
                    } else {
                        // General expanded path with `tf >= 2` entries: score via `TokenScorer64` with
                        // 4,096-doc and 128-doc block pruning and `advance_to`.
                        let scorer = TokenScorer64::new(rt, n_docs);
                        score_multi_on_base64(non_exact, &[scorer], avgdl, base, &mut top, res)?;
                    }
                }
            }
        }
    }

    Ok(top.finish())
}

/// Multi-token (or general expanded) exact Block-Max WAND scorer over a clean base segment using
/// per-sub-block `ExtraTfCursor64` upper bounds and `roaring::Iter::advance_to`.
fn score_multi_on_base64(
    matched: &Candidates,
    scorers: &[TokenScorer64<'_>],
    avgdl: f32,
    base: &FtsSegmentReader,
    top: &mut TopKState<'_>,
    res: &dyn Resources,
) -> Result<()> {
    let dir = &base.meta().doc_len_dir;
    if dir.is_empty() {
        return Ok(());
    }
    // Fast path: every scorer is exact, has no `extra_tf` (`tf_all == 1`), and has a constant
    // per-doc weight (`title_same_as_all` => `w = 2.0`, or `title_opt.is_none()` => `w = 1.0`).
    // Total score is strictly monotonically decreasing in `dl` alone, so a single `dl_cap` /
    // `eff_cap` prunes 4,096-doc blocks, 128-doc sub-blocks, and individual docs with one `u16`
    // comparison and zero bitmap containment checks.
    let mut const_terms: Vec<(f32, f32)> = Vec::with_capacity(scorers.len());
    let mut all_const = !scorers.is_empty();
    for s in scorers {
        if !s.expanded.is_empty() {
            all_const = false;
            break;
        }
        let Some((all_pl, title_opt)) = s.exact else {
            all_const = false;
            break;
        };
        if !all_pl.extra_tf.is_empty() {
            all_const = false;
            break;
        }
        match title_opt {
            None => const_terms.push((s.idf, 1.0)),
            Some(tp)
                if Arc::ptr_eq(&tp.bm, &all_pl.bm)
                    && Arc::ptr_eq(&tp.extra_tf, &all_pl.extra_tf) =>
            {
                const_terms.push((s.idf, 2.0));
            }
            Some(_) => {
                all_const = false;
                break;
            }
        }
    }
    if all_const {
        let eval_dl = |dl: u16| -> f32 {
            let norm = bm25_norm(dl, avgdl);
            let mut sum = 0.0f32;
            for &(idf, w) in &const_terms {
                sum += bm25_term_with_norm(idf, w, norm);
            }
            sum
        };
        let compute_dl_cap = |threshold: f32| -> u16 {
            if threshold <= 0.0 {
                return u16::MAX;
            }
            if eval_dl(1) < threshold {
                return 0;
            }
            if eval_dl(u16::MAX) >= threshold {
                return u16::MAX;
            }
            let (mut lo, mut hi) = (1u32, u32::from(u16::MAX));
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                if eval_dl(mid as u16) >= threshold {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            lo as u16
        };
        let gmin = base.meta().global_min_dl.max(1);
        let mut dl_cap = if let Some(floor) = top.floor() {
            let cap = compute_dl_cap(floor.score);
            if cap < gmin {
                return Ok(());
            }
            cap
        } else {
            u16::MAX
        };
        let mut block_idx = 0usize;
        let mut cached_blk: Option<(usize, Arc<DocLenBlock>)> = None;
        let mut checked = 0usize;
        for (hi, rb) in matched.chunks() {
            let chunk_base = hi << 16;
            let mut iter = rb.iter();
            let mut pending = iter.next();
            while let Some(lo) = pending {
                checked += 1;
                if (checked & 0xff) == 0 {
                    res.check_cancel()?;
                }
                let doc_id = chunk_base | u64::from(lo);
                while block_idx < dir.len() && dir[block_idx].last_doc_id < doc_id {
                    block_idx += 1;
                }
                if block_idx >= dir.len() {
                    return Ok(());
                }
                let dref = &dir[block_idx];
                if doc_id < dref.first_doc_id {
                    pending = advance_chunk_iter(&mut iter, hi, dref.first_doc_id);
                    continue;
                }
                let end_id = dref.last_doc_id;
                if let Some(floor) = top.floor() {
                    let bmin = dref.min_dl.max(1);
                    let skip = bmin > dl_cap
                        || (!top.include_ties
                            && bmin == dl_cap
                            && eval_dl(bmin).to_bits() == floor.score.to_bits()
                            && doc_id >= floor.doc_id);
                    if skip {
                        block_idx += 1;
                        pending = advance_chunk_iter(&mut iter, hi, end_id.saturating_add(1));
                        continue;
                    }
                }
                let blk = match &cached_blk {
                    Some((idx, b)) if *idx == block_idx => Arc::clone(b),
                    _ => {
                        let b = base.read_doc_len_block(block_idx)?;
                        cached_blk = Some((block_idx, Arc::clone(&b)));
                        b
                    }
                };
                match blk.as_ref() {
                    DocLenBlock::Dense {
                        first_doc_id,
                        lengths,
                        sub_min_dl,
                    } => {
                        let mut cur_lo = Some(lo);
                        pending = None;
                        while let Some(nlo) = cur_lo {
                            let d = chunk_base | u64::from(nlo);
                            if d > end_id {
                                pending = Some(nlo);
                                break;
                            }
                            let rel = (d - *first_doc_id) as usize;
                            let sub = rel >> WAND_BLOCK_SHIFT;
                            let sub_last = first_doc_id
                                .saturating_add((((sub + 1) << WAND_BLOCK_SHIFT) - 1) as u64)
                                .min(end_id);
                            let mut eff_cap = dl_cap;
                            if let Some(floor) = top.floor() {
                                if !top.include_ties
                                    && dl_cap > 0
                                    && d >= floor.doc_id
                                    && eval_dl(dl_cap).to_bits() == floor.score.to_bits()
                                {
                                    eff_cap = dl_cap - 1;
                                }
                                let sm = sub_min_dl.get(sub).copied().unwrap_or(1).max(1);
                                if sm > eff_cap {
                                    cur_lo = sub_last
                                        .checked_add(1)
                                        .and_then(|next| advance_chunk_iter(&mut iter, hi, next));
                                    continue;
                                }
                            }
                            let mut sub_lo = Some(nlo);
                            cur_lo = None;
                            while let Some(slo) = sub_lo {
                                let sd = chunk_base | u64::from(slo);
                                if sd > sub_last {
                                    cur_lo = Some(slo);
                                    break;
                                }
                                checked += 1;
                                if (checked & 0x3ff) == 0 {
                                    res.check_cancel()?;
                                }
                                let srel = (sd - *first_doc_id) as usize;
                                let dl = lengths[srel].max(1);
                                if !top.is_full() || dl <= eff_cap {
                                    let score = eval_dl(dl);
                                    if top.push(sd, score)?
                                        && let Some(floor) = top.floor()
                                    {
                                        dl_cap = compute_dl_cap(floor.score);
                                        if dl_cap < gmin {
                                            return Ok(());
                                        }
                                        eff_cap = if !top.include_ties
                                            && dl_cap > 0
                                            && sd >= floor.doc_id
                                            && eval_dl(dl_cap).to_bits() == floor.score.to_bits()
                                        {
                                            dl_cap - 1
                                        } else {
                                            dl_cap
                                        };
                                    }
                                }
                                sub_lo = iter.next();
                            }
                        }
                    }
                    DocLenBlock::Sparse { .. } => {
                        let mut cur_lo = Some(lo);
                        pending = None;
                        while let Some(nlo) = cur_lo {
                            let d = chunk_base | u64::from(nlo);
                            if d > end_id {
                                pending = Some(nlo);
                                break;
                            }
                            checked += 1;
                            if (checked & 0x3ff) == 0 {
                                res.check_cancel()?;
                            }
                            let dl = blk.get(d).unwrap_or(1).max(1);
                            if !top.is_full() || dl <= dl_cap {
                                let score = eval_dl(dl);
                                if top.push(d, score)?
                                    && let Some(floor) = top.floor()
                                {
                                    dl_cap = compute_dl_cap(floor.score);
                                    if dl_cap < gmin {
                                        return Ok(());
                                    }
                                }
                            }
                            cur_lo = iter.next();
                        }
                    }
                }
            }
        }
        return Ok(());
    }

    // Prepare per-scorer exact `extra_tf` cursors when a scorer has no expansions (common AND path).
    let mut exact_all_cur: Vec<Option<ExtraTfCursor64<'_>>> = scorers
        .iter()
        .map(|s| {
            if s.expanded.is_empty() {
                s.exact.map(|(a, _)| ExtraTfCursor64::new(&a.extra_tf))
            } else {
                None
            }
        })
        .collect();
    let mut exact_title_cur: Vec<Option<ExtraTfCursor64<'_>>> = scorers
        .iter()
        .map(|s| {
            if s.expanded.is_empty() {
                s.exact
                    .and_then(|(_, t)| t.map(|tp| ExtraTfCursor64::new(&tp.extra_tf)))
            } else {
                None
            }
        })
        .collect();
    let exact_title_same: Vec<bool> = scorers
        .iter()
        .map(|s| {
            s.expanded.is_empty()
                && s.exact.is_some_and(|(a, t)| {
                    t.is_some_and(|tp| {
                        Arc::ptr_eq(&tp.bm, &a.bm) && Arc::ptr_eq(&tp.extra_tf, &a.extra_tf)
                    })
                })
        })
        .collect();

    let mut block_idx = 0usize;
    let mut cached_blk: Option<(usize, Arc<DocLenBlock>)> = None;
    let mut checked = 0usize;
    let mut sub_all_slices: Vec<&[(u64, u16)]> = vec![&[]; scorers.len()];
    let mut sub_title_slices: Vec<&[(u64, u16)]> = vec![&[]; scorers.len()];

    for (hi, rb) in matched.chunks() {
        let chunk_base = hi << 16;
        let mut iter = rb.iter();
        let mut pending = iter.next();
        while let Some(lo) = pending {
            checked += 1;
            if (checked & 0xff) == 0 {
                res.check_cancel()?;
            }
            let doc_id = chunk_base | u64::from(lo);
            while block_idx < dir.len() && dir[block_idx].last_doc_id < doc_id {
                block_idx += 1;
            }
            if block_idx >= dir.len() {
                return Ok(());
            }
            let dref = &dir[block_idx];
            if doc_id < dref.first_doc_id {
                pending = advance_chunk_iter(&mut iter, hi, dref.first_doc_id);
                continue;
            }
            let end_id = dref.last_doc_id;
            if top.is_full() {
                let block_ub: f32 = scorers
                    .iter()
                    .map(|s| s.upper_bound(dref.min_dl.max(1), avgdl))
                    .sum();
                if top.can_prune(block_ub, doc_id) {
                    block_idx += 1;
                    pending = advance_chunk_iter(&mut iter, hi, end_id.saturating_add(1));
                    continue;
                }
            }

            let blk = match &cached_blk {
                Some((idx, b)) if *idx == block_idx => Arc::clone(b),
                _ => {
                    let b = base.read_doc_len_block(block_idx)?;
                    cached_blk = Some((block_idx, Arc::clone(&b)));
                    b
                }
            };
            match blk.as_ref() {
                DocLenBlock::Dense {
                    first_doc_id,
                    lengths,
                    sub_min_dl,
                } => {
                    let mut cur_lo = Some(lo);
                    pending = None;
                    while let Some(nlo) = cur_lo {
                        let d = chunk_base | u64::from(nlo);
                        if d > end_id {
                            pending = Some(nlo);
                            break;
                        }
                        let rel = (d - *first_doc_id) as usize;
                        let sub = rel >> WAND_BLOCK_SHIFT;
                        let sub_start =
                            first_doc_id.saturating_add((sub << WAND_BLOCK_SHIFT) as u64);
                        let sub_last = first_doc_id
                            .saturating_add((((sub + 1) << WAND_BLOCK_SHIFT) - 1) as u64)
                            .min(end_id);

                        // Compute per-sub-block `extra_tf` slices (and upper bound when top-K is full).
                        let need_ub = top.is_full();
                        let sm = sub_min_dl.get(sub).copied().unwrap_or(1).max(1);
                        let mut sub_ub = 0.0f32;
                        for (si, s) in scorers.iter().enumerate() {
                            if let Some(cur) = exact_all_cur[si].as_mut() {
                                let (all_sl, max_all_extra) = cur.block_slice(sub_start, sub_last);
                                sub_all_slices[si] = all_sl;
                                let max_title = if exact_title_same[si] {
                                    sub_title_slices[si] = all_sl;
                                    max_all_extra.max(1)
                                } else if let Some(tcur) = exact_title_cur[si].as_mut() {
                                    let (tsl, max_t_extra) = tcur.block_slice(sub_start, sub_last);
                                    sub_title_slices[si] = tsl;
                                    max_t_extra.max(1)
                                } else {
                                    sub_title_slices[si] = &[];
                                    0
                                };
                                if need_ub {
                                    let max_all = max_all_extra.max(1);
                                    sub_ub += bm25_term(
                                        s.idf,
                                        weighted_tf(max_all, max_title),
                                        sm,
                                        avgdl,
                                    );
                                }
                            } else if need_ub {
                                sub_ub += s.upper_bound(sm, avgdl);
                            }
                        }
                        if need_ub && top.can_prune(sub_ub, d) {
                            cur_lo = sub_last
                                .checked_add(1)
                                .and_then(|next| advance_chunk_iter(&mut iter, hi, next));
                            continue;
                        }

                        let mut sub_lo = Some(nlo);
                        cur_lo = None;
                        while let Some(slo) = sub_lo {
                            let sd = chunk_base | u64::from(slo);
                            if sd > sub_last {
                                cur_lo = Some(slo);
                                break;
                            }
                            checked += 1;
                            if (checked & 0x3ff) == 0 {
                                res.check_cancel()?;
                            }
                            let srel = (sd - *first_doc_id) as usize;
                            let dl = lengths[srel].max(1);
                            let norm = bm25_norm(dl, avgdl);
                            let mut score = 0.0f32;
                            for (si, s) in scorers.iter().enumerate() {
                                if exact_all_cur[si].is_some() {
                                    let (_, title_opt) = s.exact.expect("exact scorer");
                                    let tf_all = lookup_tf_in_slice64(sub_all_slices[si], sd);
                                    let tf_title = if exact_title_same[si] {
                                        tf_all
                                    } else {
                                        match title_opt {
                                            Some(tp) if tp.bm.contains(sd) => {
                                                lookup_tf_in_slice64(sub_title_slices[si], sd)
                                            }
                                            _ => 0,
                                        }
                                    };
                                    score += bm25_term_with_norm(
                                        s.idf,
                                        weighted_tf(tf_all, tf_title),
                                        norm,
                                    );
                                } else {
                                    score += s.score_doc(sd, norm);
                                }
                            }
                            top.push(sd, score)?;
                            sub_lo = iter.next();
                        }
                    }
                }
                DocLenBlock::Sparse { .. } => {
                    let mut cur_lo = Some(lo);
                    pending = None;
                    while let Some(nlo) = cur_lo {
                        let d = chunk_base | u64::from(nlo);
                        if d > end_id {
                            pending = Some(nlo);
                            break;
                        }
                        checked += 1;
                        if (checked & 0x3ff) == 0 {
                            res.check_cancel()?;
                        }
                        let dl = blk.get(d).unwrap_or(1).max(1);
                        let norm = bm25_norm(dl, avgdl);
                        let mut score = 0.0f32;
                        for s in scorers {
                            score += s.score_doc(d, norm);
                        }
                        top.push(d, score)?;
                        cur_lo = iter.next();
                    }
                }
            }
        }
    }
    Ok(())
}

/// Exact 64-bit Okapi BM25 top-K scorer with tiered Block-Max WAND pruning over 4,096-doc and
/// 128-doc blocks on clean base segments, falling back cleanly across arbitrary 64-bit chunks and
/// multi-segment layers.
#[allow(clippy::too_many_arguments)]
fn score_top_k64(
    matched: &Candidates,
    resolved: &[ResolvedToken64],
    doc_count: u64,
    total_doc_len: u64,
    plan: &LayerPlan<'_>,
    limit: usize,
    include_ties: bool,
    res: &dyn Resources,
) -> Result<Vec<(u64, f32)>> {
    let n_docs = doc_count.max(1) as f32;
    let avgdl = (total_doc_len.max(1) as f32 / n_docs).max(1.0);

    if let Some(base) = plan.single_clean_base
        && !base.meta().doc_len_dir.is_empty()
    {
        if resolved.len() == 1 {
            return score_single_token64(
                matched,
                &resolved[0],
                n_docs,
                avgdl,
                base,
                limit,
                include_ties,
                res,
            );
        }
        let scorers: Vec<TokenScorer64<'_>> = resolved
            .iter()
            .map(|rt| TokenScorer64::new(rt, n_docs))
            .collect();
        let mut top = TopKState::new(limit, include_ties, res);
        score_multi_on_base64(matched, &scorers, avgdl, base, &mut top, res)?;
        return Ok(top.finish());
    }

    let scorers: Vec<TokenScorer64<'_>> = resolved
        .iter()
        .map(|rt| TokenScorer64::new(rt, n_docs))
        .collect();
    let mut top = TopKState::new(limit, include_ties, res);

    // General multi-layer / overlay path with global-min upper-bound short-circuiting.
    let global_min = plan.global_min_dl();
    let global_ub: f32 = scorers
        .iter()
        .map(|s| s.upper_bound(global_min, avgdl))
        .sum();
    for (idx, doc_id) in matched.iter().enumerate() {
        if (idx & 0x3ff) == 0 {
            res.check_cancel()?;
        }
        if !include_ties
            && let Some(floor) = top.floor()
            && (global_ub < floor.score
                || (global_ub.to_bits() == floor.score.to_bits() && doc_id >= floor.doc_id))
        {
            break;
        }
        let dl = plan.doc_len(doc_id)?.unwrap_or(1).max(1);
        let norm = bm25_norm(dl, avgdl);
        let mut score = 0.0f32;
        for s in &scorers {
            score += s.score_doc(doc_id, norm);
        }
        top.push(doc_id, score)?;
    }

    Ok(top.finish())
}

fn finalize_scored_heap(
    heap: BinaryHeap<ScoredDoc64>,
    ties: Vec<ScoredDoc64>,
    include_ties: bool,
) -> Vec<(u64, f32)> {
    let mut out: Vec<ScoredDoc64> = heap.into_vec();
    if include_ties && !ties.is_empty() {
        let floor_bits = out
            .iter()
            .map(|d| d.score)
            .min_by(f32::total_cmp)
            .map(f32::to_bits);
        if let Some(fb) = floor_bits {
            for t in ties {
                if t.score.to_bits() == fb {
                    out.push(t);
                }
            }
        }
    }
    out.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    out.into_iter().map(|d| (d.doc_id, d.score)).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rizzdb_core::ctx::Unmetered;
    use rizzdb_core::{ColumnId, IndexId, TableId, Timestamp};
    use rizzdb_log::SimVfs;
    use rizzdb_log::files::FileId;

    use crate::fts::{FtsInsertScratch, PreparedFtsDoc};
    use crate::segment::cache::NoopSegmentCache;

    use super::*;
    use crate::segment::fulltext::{
        FtsBulkBuilder64, FtsRowChange, FtsSegmentExpect, FtsSegmentReader,
        flush_fts_delta_to_segment, merge_fts_segments, write_fts_shards_to_segment,
    };

    #[test]
    fn fts_segments_parity_across_layers_and_64bit_row_ids() {
        let vfs = SimVfs::new(0xF75_0001);
        let idx = IndexId::new(1);
        let tbl = TableId::new(1);
        let cols = vec![ColumnId::new(1), ColumnId::new(2)];
        let cache: Arc<dyn crate::segment::cache::SegmentCache> =
            Arc::new(NoopSegmentCache::unlimited());
        let res = Unmetered { micros: 0 };

        // 1. Build a corpus in BOTH an in-memory `FtsDelta` and `FtsBulkBuilder64` -> base `.seg`.
        let corpus = [
            (
                0u64,
                "Quantum Photonics Laptop",
                "oled display usb-c battery life",
            ),
            (
                1,
                "Quantum Computing Guide",
                "quantum quantum quantum physics handbook",
            ),
            (
                2,
                "Wireless Mechanical Keyboard",
                "wi-fi 7 bluetooth mechanical switches",
            ),
            (
                3,
                "Ultra OLED Monitor",
                "4k oled monitor hdr color accuracy",
            ),
            (
                4,
                "Quantum Mechanics Intro",
                "quantum lattice photonics experiments",
            ),
            (
                5,
                "Studio Headphones Pro",
                "noise cancelling studio monitor headphones",
            ),
        ];
        let mut ref_delta = FtsDelta::empty();
        let mut ref_scratch = FtsInsertScratch::default();
        let mut bulk = FtsBulkBuilder64::new();
        for &(id, title, body) in &corpus {
            ref_delta.apply_row_change(
                Timestamp::new(1),
                &FtsRowChange {
                    row_id: id,
                    old_doc_len: None,
                    new_doc: Some(PreparedFtsDoc::from_text(title, body, &mut ref_scratch)),
                },
            );
            bulk.add_doc(id, title, body);
        }
        let ref_snap = FtsSnapshot {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: ref_delta,
            lower: Timestamp::new(1),
            upper: Timestamp::new(1),
        };
        let shard = bulk.into_sorted_shard();
        let base_ref = write_fts_shards_to_segment(
            &vfs,
            FileId(1),
            idx,
            tbl,
            &cols,
            vec![shard],
            true,
            Timestamp::new(1),
        )
        .unwrap();
        let base_reader = Arc::new(
            FtsSegmentReader::open(
                &vfs,
                &base_ref,
                &FtsSegmentExpect {
                    index: idx,
                    table: tbl,
                    columns: cols.clone(),
                    is_base: true,
                },
                Arc::clone(&cache),
            )
            .unwrap(),
        );

        let snap = FtsSnapshot {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            base: Some(Arc::clone(&base_reader)),
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: FtsDelta::empty(),
            lower: Timestamp::new(1),
            upper: Timestamp::new(1),
        };

        // Verify bit-identical BM25 scores across single-term, multi-term, prefix, typo, phrase!
        for q in [
            "quantum",
            "quantum photonics",
            "wifi",
            "quantu*",
            "quantm", // typo edit-distance 1
            "\"oled monitor\"",
            "\"quantum lattice\"",
            "\"oled display\"",
        ] {
            let l_res = ref_snap.search(q, None, 10, &res).unwrap();
            let s_res = snap.search(q, None, 10, &res).unwrap();
            assert_eq!(s_res.total_hits, l_res.total_hits, "query={q}");
            assert!(s_res.total_hits > 0, "expected hits for query={q}");
            assert_eq!(
                s_res.used_typo_fallback, l_res.used_typo_fallback,
                "query={q}"
            );
            let l_top: Vec<(u64, u32)> = l_res
                .top_docs
                .iter()
                .map(|&(d, s)| (d, s.to_bits()))
                .collect();
            let s_top: Vec<(u64, u32)> = s_res
                .top_docs
                .iter()
                .map(|&(d, s)| (d, s.to_bits()))
                .collect();
            assert_eq!(s_top, l_top, "bit-identical BM25 ranking for query={q}");
        }

        // 2. Apply updates, deletes, and native 64-bit RowId (> u32::MAX) inserts into delta `.seg`
        //    and merge into a new base `.seg`.
        let high_id = u64::from(u32::MAX) + 777;
        let mut scratch = FtsInsertScratch::default();
        let mut delta = FtsDelta::empty();
        // Update doc 1 (remove quantum, make it keyboard).
        let old1_dl = PreparedFtsDoc::doc_len_of_text(corpus[1].1, corpus[1].2, &mut scratch);
        delta.apply_row_change(
            Timestamp::new(2),
            &FtsRowChange {
                row_id: 1,
                old_doc_len: Some(old1_dl),
                new_doc: Some(PreparedFtsDoc::from_text(
                    "Ergonomic Keyboard",
                    "mechanical switches",
                    &mut scratch,
                )),
            },
        );
        // Delete doc 0.
        let old0_dl = PreparedFtsDoc::doc_len_of_text(corpus[0].1, corpus[0].2, &mut scratch);
        delta.apply_row_change(
            Timestamp::new(2),
            &FtsRowChange {
                row_id: 0,
                old_doc_len: Some(old0_dl),
                new_doc: None,
            },
        );
        // Insert 64-bit doc (`> u32::MAX`).
        delta.apply_row_change(
            Timestamp::new(3),
            &FtsRowChange {
                row_id: high_id,
                old_doc_len: None,
                new_doc: Some(PreparedFtsDoc::from_text(
                    "Quantum Photonics Supercomputer",
                    "quantum quantum photonics cluster",
                    &mut scratch,
                )),
            },
        );

        let d_ref = flush_fts_delta_to_segment(
            &vfs,
            FileId(2),
            idx,
            tbl,
            &cols,
            &delta,
            false,
            Timestamp::new(1),
            Timestamp::new(1),
        )
        .unwrap();
        let d_reader = Arc::new(
            FtsSegmentReader::open(
                &vfs,
                &d_ref,
                &FtsSegmentExpect {
                    index: idx,
                    table: tbl,
                    columns: cols.clone(),
                    is_base: false,
                },
                Arc::clone(&cache),
            )
            .unwrap(),
        );

        let snap_multi = FtsSnapshot {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            base: Some(Arc::clone(&base_reader)),
            deltas: vec![Arc::clone(&d_reader)],
            frozen: Vec::new(),
            active: FtsDelta::empty(),
            lower: Timestamp::new(1),
            upper: Timestamp::new(3),
        };
        assert_eq!(snap_multi.doc_count(), 6); // 6 - 1 deleted + 1 inserted
        let q_multi = snap_multi
            .search("quantum photonics", None, 10, &res)
            .unwrap();
        assert_eq!(q_multi.total_hits, 2); // doc 4 and high_id (doc 0 was deleted!)
        assert_eq!(q_multi.top_docs[0].0, high_id);
        assert!(q_multi.matched.contains(high_id));
        assert!(!q_multi.matched.contains(0));

        // 3. Merge base + delta into new base `.seg` and verify identical results.
        let merged_ref = merge_fts_segments(
            &vfs,
            FileId(3),
            idx,
            tbl,
            &cols,
            Some(base_reader.as_ref()),
            &[d_reader],
            true,
            Timestamp::new(3),
        )
        .unwrap();
        let merged_reader = Arc::new(
            FtsSegmentReader::open(
                &vfs,
                &merged_ref,
                &FtsSegmentExpect {
                    index: idx,
                    table: tbl,
                    columns: cols.clone(),
                    is_base: true,
                },
                Arc::clone(&cache),
            )
            .unwrap(),
        );
        let snap_merged = FtsSnapshot {
            index: idx,
            table: tbl,
            columns: cols,
            base: Some(merged_reader),
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: FtsDelta::empty(),
            lower: Timestamp::new(3),
            upper: Timestamp::new(3),
        };
        assert_eq!(snap_merged.doc_count(), snap_multi.doc_count());
        assert_eq!(snap_merged.total_doc_len(), snap_multi.total_doc_len());
        let q_merged = snap_merged
            .search("quantum photonics", None, 10, &res)
            .unwrap();
        assert_eq!(q_merged.total_hits, q_multi.total_hits);
        assert_eq!(q_merged.top_docs, q_multi.top_docs);
        assert_eq!(q_merged.matched, q_multi.matched);
    }
}
