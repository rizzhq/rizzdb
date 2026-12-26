//! MVCC snapshot reads, filtered facet counts, bitmap scans, and estimates over segmented
//! bitmap indexes (`ADR-0083`, `ADR-0032`, `ADR-0033`, `ADR-0008`).
//!
//! A [`BitmapSnapshot`] captures an immutable point-in-time view of an index:
//! `(base, deltas, frozen, active, lower, upper)`.
//! - `base + deltas + frozen + active` is exact at `upper`.
//! - For any `read_ts` in `lower..=upper`, every row modified in `(read_ts, upper]` is in
//!   `dirty_after(pos, read_ts)` (empty in O(1) when `read_ts == upper`).
//! - When `dirty_after(pos, read_ts)` is non-empty, condition sets union `dirty_after` so
//!   `cond(s)` is an exact ADR-0008 superset of rows satisfying `s` at `read_ts`, while clean
//!   counts and clean matches exclude `X = W ∪ ⋃ dirty_after` and recheck `(X \ W) ∩ reach`
//!   against the row store at `read_ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{ColumnId, IndexId, Result, Row, RowId, TableDef, TableId, Timestamp, Value};

use crate::facets::{
    BitmapScan, Estimate, FacetCounts, FacetPlan, FacetRequest, FacetSelect, IndexColumn, OwnRow,
    ScanRows,
};
use crate::pbitmap::{Candidates, DenseCandidates};
use crate::segment::bitmap::{BitmapSegmentReader, Polarity, PositionHeader, is_empty_value_range};
use crate::segment::delta::BitmapDelta;
use crate::source::RowSource;

/// Immutable wait-free snapshot of one segmented bitmap index (`ADR-0083`).
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct BitmapSnapshot {
    /// Index identifier.
    pub index: IndexId,
    /// Owning table identifier.
    pub table: TableId,
    /// Position metadata in definition order.
    pub positions: Vec<PositionHeader>,
    /// Optional base segment covering `0..=base.max_ts`.
    pub base: Option<Arc<BitmapSegmentReader>>,
    /// Chronologically ordered delta segments (oldest first).
    pub deltas: Vec<Arc<BitmapSegmentReader>>,
    /// Frozen in-memory deltas awaiting flush to `.seg` (oldest first).
    pub frozen: Vec<Arc<BitmapDelta>>,
    /// Active in-memory delta (`PMap`-backed, O(1) cloned at publish).
    pub active: BitmapDelta,
    /// Minimum snapshot timestamp whose dirty set is complete in this snapshot.
    pub lower: Timestamp,
    /// Exact commit timestamp represented by `base + deltas + frozen + active`.
    pub upper: Timestamp,
}

impl BitmapSnapshot {
    /// Creates an empty snapshot covering `lower..=upper`.
    pub fn empty(
        index: IndexId,
        table: TableId,
        positions: Vec<PositionHeader>,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Self {
        let num_pos = positions.len();
        Self {
            index,
            table,
            positions,
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: BitmapDelta::empty(num_pos),
            lower,
            upper,
        }
    }

    /// Whether this snapshot covers `read_ts` (`lower <= read_ts`).
    ///
    /// Commits on the indexed table apply synchronously in `CommitSection` before `visible_ts`
    /// advances, whereas commits on other tables advance `visible_ts` past `self.upper` without
    /// invalidating this index's snapshot (`ADR-0107`).
    #[inline]
    pub fn covers(&self, read_ts: Timestamp) -> bool {
        self.lower <= read_ts
    }

    /// Approximate resident memory of the in-memory deltas (active + frozen) in bytes.
    pub fn delta_bytes(&self) -> u64 {
        let frozen_b: u64 = self.frozen.iter().map(|f| f.approx_bytes()).sum();
        self.active.approx_bytes().saturating_add(frozen_b)
    }

    /// Exact set of rows modified at position `pos` strictly after `read_ts` (`ts > read_ts`).
    /// O(1) empty on the latest snapshot (`read_ts >= self.upper`).
    pub fn dirty_after(&self, pos: usize, read_ts: Timestamp) -> Candidates {
        let mut out = Candidates::new();
        if read_ts >= self.upper {
            return out;
        }
        if let Some(b) = &self.base {
            b.accumulate_dirty_after(pos, read_ts, &mut out);
        }
        for d in &self.deltas {
            d.accumulate_dirty_after(pos, read_ts, &mut out);
        }
        for f in &self.frozen {
            f.accumulate_dirty_after(pos, read_ts, &mut out);
        }
        self.active.accumulate_dirty_after(pos, read_ts, &mut out);
        out
    }

    /// Exact set of live rows of this index as of `self.upper` (O(1) over metadata bitmaps,
    /// without reading any value data blocks).
    pub fn live_rows_at_upper(&self) -> Candidates {
        let mut live = self
            .base
            .as_ref()
            .map(|b| b.meta().live_ins.clone())
            .unwrap_or_default();
        for d in &self.deltas {
            live.and_not_assign(&d.meta().live_del);
            live.or_assign(&d.meta().live_ins);
        }
        for f in &self.frozen {
            live.and_not_assign_pbitmap(&f.live_del);
            live.or_assign_pbitmap(&f.live_ins);
        }
        live.and_not_assign_pbitmap(&self.active.live_del);
        live.or_assign_pbitmap(&self.active.live_ins);
        live
    }

    /// Fast O(1) upper bound on the number of live rows (exact at `upper`, plus dirty count if
    /// `read_ts < upper`).
    pub fn rows_upper_bound(&self, read_ts: Timestamp) -> u64 {
        let mut n = self.base.as_ref().map_or(0u64, |b| b.meta().row_count);
        for d in &self.deltas {
            n = n.saturating_add(d.meta().live_ins.len());
        }
        for f in &self.frozen {
            n = n.saturating_add(f.live_ins.len());
        }
        n = n.saturating_add(self.active.live_ins.len());
        if read_ts < self.upper && !self.positions.is_empty() {
            n = n.saturating_add(self.dirty_after(0, read_ts).len());
        }
        n
    }

    /// Exact set of rows whose code at `pos` equals `value` as of `self.upper`.
    pub fn effective_bitmap_at_upper(&self, pos: usize, value: &Value) -> Result<Candidates> {
        let mut bm = match &self.base {
            Some(b) => b.get_value(pos, Polarity::Add, value)?.unwrap_or_default(),
            None => Candidates::new(),
        };
        for d in &self.deltas {
            if let Some(del) = d.get_value(pos, Polarity::Del, value)? {
                bm.and_not_assign(&del);
            }
            if let Some(add) = d.get_value(pos, Polarity::Add, value)? {
                bm.or_assign(&add);
            }
        }
        for f in &self.frozen {
            if let Some(del) = f.positions[pos].del.get(value) {
                bm.and_not_assign_pbitmap(del);
            }
            if let Some(add) = f.positions[pos].add.get(value) {
                bm.or_assign_pbitmap(add);
            }
        }
        if let Some(del) = self.active.positions[pos].del.get(value) {
            bm.and_not_assign_pbitmap(del);
        }
        if let Some(add) = self.active.positions[pos].add.get(value) {
            bm.or_assign_pbitmap(add);
        }
        Ok(bm)
    }

    /// ADR-0008 conservative candidate superset for non-NULL codes at `pos` falling in
    /// `(lower, upper)` at `read_ts`, using hierarchical level-trees on the base segment and
    /// exact chronological signed-delta application across deltas, frozen, and active layers,
    /// polling cancellation and metering intermediate bitmaps against `res`.
    pub fn range_candidates(
        &self,
        pos: usize,
        lower: Bound<&Value>,
        upper: Bound<&Value>,
        read_ts: Timestamp,
        res: &dyn Resources,
    ) -> Result<Candidates> {
        let eff_lo = match lower {
            Bound::Unbounded => Bound::Excluded(&Value::Null),
            other => other,
        };
        let mut bm = Candidates::new();
        if is_empty_value_range(eff_lo, upper) {
            return Ok(bm);
        }
        let mut held = rizzdb_core::ctx::Reservation::new(res);
        let mut bm_bytes = 0usize;
        let charge_bm = |c: &Candidates,
                         tracked: &mut usize,
                         held: &mut rizzdb_core::ctx::Reservation<'_>|
         -> Result<()> {
            let now = c.approx_bytes();
            if now > *tracked {
                held.grow(now - *tracked)?;
                *tracked = now;
            }
            Ok(())
        };
        if let Some(b) = &self.base {
            b.range_union(pos, Polarity::Add, eff_lo, upper, &mut bm, res)?;
            charge_bm(&bm, &mut bm_bytes, &mut held)?;
        }
        for d in &self.deltas {
            res.check_cancel()?;
            let mut del = Candidates::new();
            d.range_union(pos, Polarity::Del, eff_lo, upper, &mut del, res)?;
            if !del.is_empty() {
                bm.and_not_assign(&del);
            }
            drop(del);
            d.range_union(pos, Polarity::Add, eff_lo, upper, &mut bm, res)?;
            charge_bm(&bm, &mut bm_bytes, &mut held)?;
        }
        for f in &self.frozen {
            res.check_cancel()?;
            for (step, (_, del)) in f.positions[pos].del.range((eff_lo, upper)).enumerate() {
                if (step & 0xff) == 0 {
                    res.check_cancel()?;
                }
                bm.and_not_assign_pbitmap(del);
            }
            for (step, (_, add)) in f.positions[pos].add.range((eff_lo, upper)).enumerate() {
                if (step & 0xff) == 0 {
                    res.check_cancel()?;
                }
                bm.or_assign_pbitmap(add);
            }
            charge_bm(&bm, &mut bm_bytes, &mut held)?;
        }
        for (step, (_, del)) in self.active.positions[pos]
            .del
            .range((eff_lo, upper))
            .enumerate()
        {
            if (step & 0xff) == 0 {
                res.check_cancel()?;
            }
            bm.and_not_assign_pbitmap(del);
        }
        for (step, (_, add)) in self.active.positions[pos]
            .add
            .range((eff_lo, upper))
            .enumerate()
        {
            if (step & 0xff) == 0 {
                res.check_cancel()?;
            }
            bm.or_assign_pbitmap(add);
        }
        if read_ts < self.upper {
            res.check_cancel()?;
            let dirty = self.dirty_after(pos, read_ts);
            bm.or_assign(&dirty);
        }
        charge_bm(&bm, &mut bm_bytes, &mut held)?;
        Ok(bm)
    }

    /// Fast cardinality upper bound for non-NULL codes at `pos` falling in `(lower, upper)` at
    /// `read_ts` (zero data-block I/O on base and delta segments).
    pub fn range_cardinality(
        &self,
        pos: usize,
        lower: Bound<&Value>,
        upper: Bound<&Value>,
        read_ts: Timestamp,
    ) -> u64 {
        let eff_lo = match lower {
            Bound::Unbounded => Bound::Excluded(&Value::Null),
            other => other,
        };
        if is_empty_value_range(eff_lo, upper) {
            return 0;
        }
        let mut sum = self.base.as_ref().map_or(0u64, |b| {
            b.range_cardinality_upper_bound(pos, Polarity::Add, eff_lo, upper)
        });
        for d in &self.deltas {
            sum = sum.saturating_add(d.range_cardinality_upper_bound(
                pos,
                Polarity::Add,
                eff_lo,
                upper,
            ));
        }
        for f in &self.frozen {
            for (_, add) in f.positions[pos].add.range((eff_lo, upper)) {
                sum = sum.saturating_add(add.len());
            }
        }
        for (_, add) in self.active.positions[pos].add.range((eff_lo, upper)) {
            sum = sum.saturating_add(add.len());
        }
        if read_ts < self.upper {
            sum = sum.saturating_add(self.dirty_after(pos, read_ts).len());
        }
        sum
    }

    /// ADR-0008 conservative candidate superset for `pos ∈ values` at `read_ts`:
    /// `(⋃_{v ∈ values} effective_bitmap_at_upper(pos, v)) ∪ dirty_after(pos, read_ts)`.
    pub fn condition_candidates(
        &self,
        pos: usize,
        values: &[Value],
        read_ts: Timestamp,
        res: &dyn Resources,
    ) -> Result<Candidates> {
        if self.positions[pos].bands.is_some()
            && let Some((lo, hi)) = contiguous_band_run(values)
        {
            return self.range_candidates(
                pos,
                Bound::Included(&lo),
                Bound::Included(&hi),
                read_ts,
                res,
            );
        }
        let mut held = rizzdb_core::ctx::Reservation::new(res);
        let mut out = Candidates::new();
        let mut out_bytes = 0usize;
        for v in values {
            res.check_cancel()?;
            let bm = self.effective_bitmap_at_upper(pos, v)?;
            out.or_assign(&bm);
            let now = out.approx_bytes();
            if now > out_bytes {
                held.grow(now - out_bytes)?;
                out_bytes = now;
            }
        }
        if read_ts < self.upper {
            res.check_cancel()?;
            let dirty = self.dirty_after(pos, read_ts);
            out.or_assign(&dirty);
            let now = out.approx_bytes();
            if now > out_bytes {
                held.grow(now - out_bytes)?;
            }
        }
        Ok(out)
    }

    /// Fast cardinality upper bound for `pos ∈ values` at `read_ts` (for planner estimates).
    pub fn condition_cardinality(
        &self,
        pos: usize,
        values: &[Value],
        read_ts: Timestamp,
    ) -> Result<u64> {
        if self.positions[pos].bands.is_some()
            && let Some((lo, hi)) = contiguous_band_run(values)
        {
            return Ok(self.range_cardinality(
                pos,
                Bound::Included(&lo),
                Bound::Included(&hi),
                read_ts,
            ));
        }
        let mut sum = 0u64;
        for v in values {
            sum = sum.saturating_add(self.effective_bitmap_at_upper(pos, v)?.len());
        }
        if read_ts < self.upper {
            sum = sum.saturating_add(self.dirty_after(pos, read_ts).len());
        }
        Ok(sum)
    }

    /// Candidate superset for a [`FacetSelect`] (discrete values or range).
    pub fn select_candidates(
        &self,
        sel: &FacetSelect,
        read_ts: Timestamp,
        res: &dyn Resources,
    ) -> Result<Candidates> {
        let pos = usize::from(sel.position);
        match &sel.range {
            Some((lo, hi)) => self.range_candidates(pos, lo.as_ref(), hi.as_ref(), read_ts, res),
            None => self.condition_candidates(pos, &sel.values, read_ts, res),
        }
    }

    /// Cardinality upper bound for a [`FacetSelect`] (discrete values or range).
    pub fn select_cardinality(&self, sel: &FacetSelect, read_ts: Timestamp) -> Result<u64> {
        let pos = usize::from(sel.position);
        match &sel.range {
            Some((lo, hi)) => Ok(self.range_cardinality(pos, lo.as_ref(), hi.as_ref(), read_ts)),
            None => self.condition_cardinality(pos, &sel.values, read_ts),
        }
    }

    /// Computes exact clean counts per value at `pos` over clean row set `clean` (or all rows
    /// excluding `x` when `clean` is `None`), using signed `i64` accumulation across base +
    /// deltas + frozen + active with zero bitmap cloning (`ADR-0083`), bounded by `rc`.
    pub fn clean_value_counts(
        &self,
        pos: usize,
        clean: Option<&DenseCandidates>,
        x: &Candidates,
        rc: &dyn Resources,
    ) -> Result<BTreeMap<Value, usize>> {
        rc.check_cancel()?;
        let mut held = rizzdb_core::ctx::Reservation::new(rc);
        let count_cand = |bm: &Candidates| -> u64 {
            match clean {
                Some(dc) => dc.and_len_candidates(bm),
                None if x.is_empty() => bm.len(),
                None => bm.len() - x.and_len_candidates(bm),
            }
        };

        let has_overlays = !self.deltas.is_empty()
            || !self.frozen.is_empty()
            || !self.active.positions[pos].add.is_empty()
            || !self.active.positions[pos].del.is_empty();
        if !has_overlays {
            let mut out = BTreeMap::new();
            if let Some(base) = &self.base {
                for entry in base.blocks(pos, Polarity::Add) {
                    rc.check_cancel()?;
                    let block = base.read_block(entry)?;
                    for (i, (v, bm)) in block.entries.iter().enumerate() {
                        if i.is_multiple_of(256) {
                            rc.check_cancel()?;
                        }
                        let n = count_cand(bm);
                        if n > 0 {
                            if !out.contains_key(v) {
                                held.grow(
                                    rizzdb_core::query_memory::value_bytes(v).saturating_add(64),
                                )?;
                            }
                            out.insert(v.clone(), usize::try_from(n).expect("fits usize"));
                        }
                    }
                }
            }
            return Ok(out);
        }

        let mut acc: BTreeMap<Value, i64> = BTreeMap::new();
        let add_acc = |acc: &mut BTreeMap<Value, i64>,
                       held: &mut rizzdb_core::ctx::Reservation<'_>,
                       v: &Value,
                       delta: i64|
         -> Result<()> {
            if let Some(cur) = acc.get_mut(v) {
                *cur += delta;
            } else {
                held.grow(rizzdb_core::query_memory::value_bytes(v).saturating_add(64))?;
                acc.insert(v.clone(), delta);
            }
            Ok(())
        };
        let count_pbm = |bm: &crate::pbitmap::PBitmap| -> u64 {
            match clean {
                Some(dc) => dc.and_len(bm),
                None if x.is_empty() => bm.len(),
                None => bm.len() - x.and_len(bm),
            }
        };

        if let Some(base) = &self.base {
            for entry in base.blocks(pos, Polarity::Add) {
                rc.check_cancel()?;
                let block = base.read_block(entry)?;
                for (i, (v, bm)) in block.entries.iter().enumerate() {
                    if i.is_multiple_of(256) {
                        rc.check_cancel()?;
                    }
                    let n = count_cand(bm);
                    if n > 0 {
                        add_acc(&mut acc, &mut held, v, i64::try_from(n).expect("fits i64"))?;
                    }
                }
            }
        }

        for d in &self.deltas {
            for entry in d.blocks(pos, Polarity::Add) {
                rc.check_cancel()?;
                let block = d.read_block(entry)?;
                for (i, (v, bm)) in block.entries.iter().enumerate() {
                    if i.is_multiple_of(256) {
                        rc.check_cancel()?;
                    }
                    let n = count_cand(bm);
                    if n > 0 {
                        add_acc(&mut acc, &mut held, v, i64::try_from(n).expect("fits i64"))?;
                    }
                }
            }
            for entry in d.blocks(pos, Polarity::Del) {
                rc.check_cancel()?;
                let block = d.read_block(entry)?;
                for (i, (v, bm)) in block.entries.iter().enumerate() {
                    if i.is_multiple_of(256) {
                        rc.check_cancel()?;
                    }
                    let n = count_cand(bm);
                    if n > 0 {
                        add_acc(&mut acc, &mut held, v, -i64::try_from(n).expect("fits i64"))?;
                    }
                }
            }
        }

        for f in &self.frozen {
            rc.check_cancel()?;
            for (i, (v, bm)) in f.positions[pos].add.iter().enumerate() {
                if i.is_multiple_of(256) {
                    rc.check_cancel()?;
                }
                let n = count_pbm(bm);
                if n > 0 {
                    add_acc(&mut acc, &mut held, v, i64::try_from(n).expect("fits i64"))?;
                }
            }
            for (i, (v, bm)) in f.positions[pos].del.iter().enumerate() {
                if i.is_multiple_of(256) {
                    rc.check_cancel()?;
                }
                let n = count_pbm(bm);
                if n > 0 {
                    add_acc(&mut acc, &mut held, v, -i64::try_from(n).expect("fits i64"))?;
                }
            }
        }

        for (i, (v, bm)) in self.active.positions[pos].add.iter().enumerate() {
            if i.is_multiple_of(256) {
                rc.check_cancel()?;
            }
            let n = count_pbm(bm);
            if n > 0 {
                add_acc(&mut acc, &mut held, v, i64::try_from(n).expect("fits i64"))?;
            }
        }
        for (i, (v, bm)) in self.active.positions[pos].del.iter().enumerate() {
            if i.is_multiple_of(256) {
                rc.check_cancel()?;
            }
            let n = count_pbm(bm);
            if n > 0 {
                add_acc(&mut acc, &mut held, v, -i64::try_from(n).expect("fits i64"))?;
            }
        }

        let mut out = BTreeMap::new();
        for (v, cnt) in acc {
            debug_assert!(cnt >= 0, "negative signed count {cnt} for value {v:?}");
            if cnt > 0 {
                out.insert(v, usize::try_from(cnt).expect("fits usize"));
            }
        }
        Ok(out)
    }

    /// Single-value point lookup at position 0 (returns `(candidates_superset, dirty)`),
    /// polling cancellation and charging the returned bitmaps against `res`.
    pub fn lookup_pos0(
        &self,
        value: &Value,
        read_ts: Timestamp,
        res: &dyn Resources,
    ) -> Result<(Candidates, Candidates)> {
        res.check_cancel()?;
        let mut held = rizzdb_core::ctx::Reservation::new(res);
        let dirty = self.dirty_after(0, read_ts);
        held.grow(dirty.approx_bytes())?;
        let mut cand = self.effective_bitmap_at_upper(0, value)?;
        if !dirty.is_empty() {
            cand.or_assign(&dirty);
        }
        held.grow(cand.approx_bytes())?;
        Ok((cand, dirty))
    }
}

/// Detects a contiguous ascending run of >= 4 integer band codes (`[k, k+1, ..., k+m]`) so
/// banded value lists automatically use the hierarchical level-tree range path.
fn contiguous_band_run(values: &[Value]) -> Option<(Value, Value)> {
    if values.len() < 4 {
        return None;
    }
    let first = match values[0] {
        Value::Int64(x) => x,
        _ => return None,
    };
    let mut prev = first;
    for v in &values[1..] {
        let Value::Int64(x) = *v else {
            return None;
        };
        if x != prev.checked_add(1)? {
            return None;
        }
        prev = x;
    }
    Some((Value::Int64(first), Value::Int64(prev)))
}

/// Captured snapshots of all bitmap indexes involved in a facet or bitmap-scan request.
pub type SegmentFacetRoots = BTreeMap<IndexId, Arc<BitmapSnapshot>>;

type Set = Option<Candidates>;

fn and_set(a: Set, b: &Candidates) -> Set {
    Some(match a {
        None => b.clone(),
        Some(a) => a.and(b),
    })
}

/// Precomputed filter/selection candidate sets over captured [`BitmapSnapshot`]s.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct SegmentFacetSets<'p, 'r> {
    plan: &'p FacetPlan,
    roots: SegmentFacetRoots,
    read_ts: Timestamp,
    /// `F`, `None`: every row.
    f: Set,
    /// Per selection, its column and conservative candidate set.
    selections: Vec<(ColumnId, Candidates)>,
    /// Query-memory reservation covering `f` and `selections` for the lifetime of this struct.
    _held: rizzdb_core::ctx::Reservation<'r>,
}

impl<'p, 'r> SegmentFacetSets<'p, 'r> {
    /// Builds `F` and selection candidate sets over `roots` at `read_ts`, polling cancellation
    /// and charging retained candidate bitmaps against `res`.
    pub fn new(
        plan: &'p FacetPlan,
        r: &FacetRequest,
        roots: SegmentFacetRoots,
        read_ts: Timestamp,
        res: &'r dyn Resources,
    ) -> Result<Self> {
        let mut held = rizzdb_core::ctx::Reservation::new(res);
        let cond = |s: &FacetSelect| -> Result<Candidates> {
            res.check_cancel()?;
            let snap = &roots[&s.index];
            snap.select_candidates(s, read_ts, res)
        };

        let mut f_bytes = 0usize;
        let mut f: Set = if r.rows.is_some() || r.rows_not.is_some() {
            res.check_cancel()?;
            let first = plan.positions.keys().next().expect("at least one position");
            let mut visible = roots[&first.index].live_rows_at_upper();
            let mut vis_bytes = visible.approx_bytes();
            held.grow(vis_bytes)?;
            for c in plan.positions.keys() {
                res.check_cancel()?;
                let d = roots[&c.index].dirty_after(usize::from(c.position), read_ts);
                let d_bytes = d.approx_bytes();
                if d_bytes > 0 {
                    held.grow(d_bytes)?;
                }
                visible.or_assign(&d);
                drop(d);
                if d_bytes > 0 {
                    held.shrink(d_bytes);
                }
                let next_vis = visible.approx_bytes();
                if next_vis > vis_bytes {
                    held.grow(next_vis - vis_bytes)?;
                } else if vis_bytes > next_vis {
                    held.shrink(vis_bytes - next_vis);
                }
                vis_bytes = next_vis;
            }
            let visible = match &r.rows {
                Some(rows) => rows.and(&visible),
                None => visible,
            };
            let out = match &r.rows_not {
                Some(not) => visible.and_not(not),
                None => visible,
            };
            let out_bytes = out.approx_bytes();
            if out_bytes > vis_bytes {
                held.grow(out_bytes - vis_bytes)?;
            } else if vis_bytes > out_bytes {
                held.shrink(vis_bytes - out_bytes);
            }
            f_bytes = out_bytes;
            Some(out)
        } else {
            None
        };

        for s in &r.filters {
            let c = cond(s)?;
            let next = and_set(f, &c);
            let next_bytes = next.as_ref().map_or(0, Candidates::approx_bytes);
            if next_bytes > f_bytes {
                held.grow(next_bytes - f_bytes)?;
            } else if f_bytes > next_bytes {
                held.shrink(f_bytes - next_bytes);
            }
            f_bytes = next_bytes;
            f = next;
        }

        let mut selections = Vec::with_capacity(r.selections.len());
        for s in &r.selections {
            let c = cond(s)?;
            held.grow(c.approx_bytes().saturating_add(32))?;
            selections.push((plan.column(s.at()), c));
        }

        Ok(Self {
            plan,
            roots,
            read_ts,
            f,
            selections,
            _held: held,
        })
    }

    /// Consumes the precomputed sets and returns the conservative filter candidate superset (`F`).
    pub fn into_filter_candidates(self) -> Option<Candidates> {
        self.f
    }

    /// Consumes the precomputed sets and returns `(candidates, dirty, reservation)` so the
    /// returned bitmaps remain metered until dropped (`ADR-0080`).
    pub fn into_filter_candidates_and_dirty(
        self,
        res: &'r dyn Resources,
    ) -> Result<Option<(Candidates, Candidates, Reservation<'r>)>> {
        let Self {
            plan,
            roots,
            read_ts,
            f,
            selections,
            _held: mut held,
        } = self;
        let Some(f) = f else {
            return Ok(None);
        };
        drop(selections);
        let f_bytes = f.approx_bytes();
        let cur = held.bytes();
        if f_bytes > cur {
            held.grow(f_bytes - cur)?;
        } else if cur > f_bytes {
            held.shrink(cur - f_bytes);
        }
        let dirty =
            Self::dirty_metered_parts(plan, &roots, read_ts, Candidates::new(), res, &mut held)?;
        let target = f.approx_bytes().saturating_add(dirty.approx_bytes());
        let cur = held.bytes();
        if target > cur {
            held.grow(target - cur)?;
        } else if cur > target {
            held.shrink(cur - target);
        }
        Ok(Some((f, dirty, held)))
    }

    /// `base ∪ ⋃ D(read_ts)` across every involved position, checking cancellation and metering
    /// growth against `held`.
    fn dirty_metered(
        &self,
        base: Candidates,
        res: &dyn Resources,
        held: &mut Reservation<'_>,
    ) -> Result<Candidates> {
        Self::dirty_metered_parts(self.plan, &self.roots, self.read_ts, base, res, held)
    }

    fn dirty_metered_parts(
        plan: &FacetPlan,
        roots: &SegmentFacetRoots,
        read_ts: Timestamp,
        mut base: Candidates,
        res: &dyn Resources,
        held: &mut Reservation<'_>,
    ) -> Result<Candidates> {
        let mut base_bytes = base.approx_bytes();
        held.grow(base_bytes)?;
        for c in plan.positions.keys() {
            res.check_cancel()?;
            let d = roots[&c.index].dirty_after(usize::from(c.position), read_ts);
            let d_bytes = d.approx_bytes();
            if d_bytes > 0 {
                held.grow(d_bytes)?;
            }
            base.or_assign(&d);
            drop(d);
            if d_bytes > 0 {
                held.shrink(d_bytes);
            }
            let next_bytes = base.approx_bytes();
            if next_bytes > base_bytes {
                held.grow(next_bytes - base_bytes)?;
            } else if base_bytes > next_bytes {
                held.shrink(base_bytes - next_bytes);
            }
            base_bytes = next_bytes;
        }
        Ok(base)
    }

    fn e_key(&self, column: ColumnId) -> Option<ColumnId> {
        self.selections
            .iter()
            .any(|(c, _)| *c == column)
            .then_some(column)
    }

    fn e(&self, skip: Option<ColumnId>) -> Set {
        self.selections
            .iter()
            .filter(|(c, _)| Some(*c) != skip)
            .fold(self.f.clone(), |e, (_, s)| and_set(e, s))
    }

    fn reach(
        &self,
        r: &FacetRequest,
        res: &dyn Resources,
        held: &mut Reservation<'_>,
    ) -> Result<Set> {
        let mut acc = Candidates::new();
        let mut acc_bytes = 0usize;
        for skip in r
            .counts
            .iter()
            .map(|c| Some(self.plan.column(*c)))
            .chain(std::iter::once(None))
        {
            res.check_cancel()?;
            let Some(e) = self.e(skip) else {
                if acc_bytes > 0 {
                    held.shrink(acc_bytes);
                }
                return Ok(None);
            };
            let e_bytes = e.approx_bytes();
            if e_bytes > 0 {
                held.grow(e_bytes)?;
            }
            acc.or_assign(&e);
            drop(e);
            if e_bytes > 0 {
                held.shrink(e_bytes);
            }
            let next_bytes = acc.approx_bytes();
            if next_bytes > acc_bytes {
                held.grow(next_bytes - acc_bytes)?;
            } else if acc_bytes > next_bytes {
                held.shrink(acc_bytes - next_bytes);
            }
            acc_bytes = next_bytes;
        }
        Ok(Some(acc))
    }
}

fn own_set(own: &[OwnRow<'_>]) -> Candidates {
    let mut w = Candidates::new();
    for own in own {
        w.insert(own.id.sequence);
    }
    w
}

/// Filtered, disjunctive facet counts over segmented bitmap indexes (`ADR-0032`, `ADR-0083`).
#[allow(clippy::too_many_arguments)]
pub fn facet_counts_segmented<R: RowSource + ?Sized>(
    plan: &FacetPlan,
    sets: &SegmentFacetSets<'_, '_>,
    r: &FacetRequest,
    table: &TableDef,
    read_ts: Timestamp,
    own: &[OwnRow<'_>],
    rows: &dyn Fn() -> Result<Arc<R>>,
    res: &dyn Resources,
) -> Result<FacetCounts> {
    res.check_cancel()?;
    let mut held = rizzdb_core::ctx::Reservation::new(res);
    let w = own_set(own);
    held.grow(w.approx_bytes())?;
    let x = sets.dirty_metered(w.clone(), res, &mut held)?;

    let keys: Vec<Option<ColumnId>> = r
        .counts
        .iter()
        .map(|c| sets.e_key(plan.column(*c)))
        .collect();
    let mut e_by_key: BTreeMap<Option<ColumnId>, (Set, Option<DenseCandidates>)> = BTreeMap::new();
    for key in keys.iter().copied().chain(std::iter::once(None)) {
        if let std::collections::btree_map::Entry::Vacant(vac) = e_by_key.entry(key) {
            res.check_cancel()?;
            let e = sets.e(key);
            if let Some(ref e_bm) = e {
                held.grow(e_bm.approx_bytes())?;
            }
            let clean = match &e {
                Some(e) => {
                    let clean_set = e.and_not(&x);
                    held.grow(DenseCandidates::estimated_bytes(&clean_set))?;
                    Some(DenseCandidates::new(&clean_set))
                }
                None => None,
            };
            vac.insert((e, clean));
        }
    }

    let e_all = &e_by_key[&None].0;
    let mut columns: Vec<BTreeMap<Value, usize>> = Vec::with_capacity(r.counts.len());
    for (c, key) in r.counts.iter().zip(&keys) {
        res.check_cancel()?;
        let clean = e_by_key[key].1.as_ref();
        let snap = &sets.roots[&c.index];
        let col_map = snap.clean_value_counts(usize::from(c.position), clean, &x, res)?;
        let map_bytes = col_map
            .keys()
            .map(|v| rizzdb_core::query_memory::value_bytes(v).saturating_add(48))
            .fold(0usize, usize::saturating_add);
        held.grow(map_bytes)?;
        columns.push(col_map);
    }

    let mut matched = match e_all {
        Some(e) => e.and_not(&x).len(),
        None => {
            let first = *plan.positions.keys().next().expect("at least one position");
            sets.roots[&first.index]
                .live_rows_at_upper()
                .and_not(&x)
                .len()
        }
    };

    let x_committed = x.and_not(&w);
    held.grow(x_committed.approx_bytes())?;
    let reach: Set = e_by_key
        .values()
        .try_fold(Candidates::new(), |acc, (e, _)| {
            e.as_ref().map(|e| acc.or(e))
        });
    let recheck = match reach {
        Some(reach) => x_committed.and(&reach),
        None => x_committed,
    };
    held.grow(recheck.approx_bytes())?;

    let at = |c: ColumnId| plan.columns.binary_search(&c).expect("an involved column");
    let mut matched_extra = 0_u64;
    let mut evaluate = |get: &dyn Fn(ColumnId) -> Value| -> Result<()> {
        let code = |c: IndexColumn| plan.code(c, &get(plan.column(c)));
        let meets = |s: &FacetSelect| s.matches(&code(s.at()));
        if !r.filters.iter().all(meets) {
            return Ok(());
        }
        let failed: Vec<IndexColumn> = r
            .selections
            .iter()
            .filter(|s| !meets(s))
            .map(FacetSelect::at)
            .collect();
        if failed.is_empty() {
            matched_extra += 1;
        }
        for (k, c) in r.counts.iter().enumerate() {
            if failed.iter().all(|f| f == c) {
                let key_val = code(*c);
                match columns[k].entry(key_val) {
                    std::collections::btree_map::Entry::Occupied(mut occ) => {
                        *occ.get_mut() += 1;
                    }
                    std::collections::btree_map::Entry::Vacant(vac) => {
                        let entry_bytes =
                            rizzdb_core::query_memory::value_bytes(vac.key()).saturating_add(48);
                        held.grow(entry_bytes)?;
                        vac.insert(1);
                    }
                }
            }
        }
        Ok(())
    };

    const RECHECK_CHUNK: usize = 4_096;
    let mut rows_fetched = 0usize;
    if !recheck.is_empty() {
        let src = rows()?;
        let mut chunk = Vec::with_capacity(RECHECK_CHUNK);
        let mut iter = recheck.iter().map(RowId::new);
        loop {
            chunk.clear();
            chunk.extend(iter.by_ref().take(RECHECK_CHUNK));
            if chunk.is_empty() {
                break;
            }
            res.check_cancel()?;
            rows_fetched = rows_fetched.saturating_add(chunk.len());
            let batch = src.columns(read_ts, &chunk, table, &plan.columns)?;
            for j in 0..batch.row_ids.len() {
                if (j & 0x3f) == 0 {
                    res.check_cancel()?;
                }
                evaluate(&|c| batch.columns[at(c)].get(j))?;
            }
        }
    }

    for (idx, own) in own.iter().enumerate() {
        if (idx & 0x3f) == 0 {
            res.check_cancel()?;
        }
        if let Some(row) = own.row
            && r.rows
                .as_ref()
                .is_none_or(|rows| rows.contains(own.id.sequence))
            && r.rows_not
                .as_ref()
                .is_none_or(|not| !not.contains(own.id.sequence))
        {
            evaluate(&|c| row.slot(table, c).clone())?;
        }
    }

    matched += matched_extra;
    Ok(FacetCounts {
        matched: usize::try_from(matched).expect("fits"),
        columns: columns
            .into_iter()
            .map(|m| m.into_iter().filter(|(_, n)| *n > 0).collect())
            .collect(),
        json_columns: Vec::new(),
        rows_fetched,
        bands: r
            .counts
            .iter()
            .map(|c| plan.positions[c].bands.clone())
            .collect(),
    })
}

/// Exact matched row set for a facet request without uncommitted table writes.
pub fn facet_matched_rows_segmented<R: RowSource + ?Sized>(
    plan: &FacetPlan,
    sets: &SegmentFacetSets<'_, '_>,
    r: &FacetRequest,
    table: &TableDef,
    read_ts: Timestamp,
    rows: &dyn Fn() -> Result<Arc<R>>,
    res: &dyn Resources,
) -> Result<Option<(Candidates, usize)>> {
    res.check_cancel()?;
    let Some(e_all) = sets.e(None) else {
        return Ok(None);
    };
    let mut held = Reservation::new(res);
    held.grow(e_all.approx_bytes())?;
    let x = sets.dirty_metered(Candidates::new(), res, &mut held)?;
    let mut matched = e_all.and_not(&x);
    let mut matched_bytes = matched.approx_bytes();
    held.grow(matched_bytes)?;
    let recheck = x.and(&e_all);
    held.grow(recheck.approx_bytes())?;
    if recheck.is_empty() {
        return Ok(Some((matched, 0)));
    }
    const RECHECK_CHUNK: usize = 4_096;
    let src = rows()?;
    let at = |c: ColumnId| plan.columns.binary_search(&c).expect("an involved column");
    let mut chunk = Vec::with_capacity(RECHECK_CHUNK);
    let mut iter = recheck.iter().map(RowId::new);
    let mut rechecked = 0usize;
    loop {
        chunk.clear();
        chunk.extend(iter.by_ref().take(RECHECK_CHUNK));
        if chunk.is_empty() {
            break;
        }
        res.check_cancel()?;
        rechecked = rechecked.saturating_add(chunk.len());
        let batch = src.columns(read_ts, &chunk, table, &plan.columns)?;
        for j in 0..batch.row_ids.len() {
            let meets = |s: &FacetSelect| {
                let c = s.at();
                s.matches(&plan.code(c, &batch.columns[at(plan.column(c))].get(j)))
            };
            if r.filters.iter().chain(&r.selections).all(meets) {
                matched.insert(batch.row_ids[j].sequence);
            }
        }
        let now_bytes = matched.approx_bytes();
        if now_bytes > matched_bytes {
            held.grow(now_bytes - matched_bytes)?;
            matched_bytes = now_bytes;
        }
    }
    Ok(Some((matched, rechecked)))
}

/// Bitmap conjunction scan over segmented bitmap indexes.
#[allow(clippy::too_many_arguments)]
pub fn bitmap_scan_segmented<'a, R: RowSource + ?Sized>(
    plan: &FacetPlan,
    sets: &SegmentFacetSets<'_, '_>,
    s: &BitmapScan,
    table: &TableDef,
    read_ts: Timestamp,
    own: &[OwnRow<'a>],
    rows: &dyn Fn() -> Result<Arc<R>>,
    res: &dyn Resources,
) -> Result<ScanRows<'a>> {
    res.check_cancel()?;
    let mut held = Reservation::new(res);
    let c = sets.f.clone().expect("a bitmap scan has a condition");
    held.grow(c.approx_bytes())?;
    let w = own_set(own);
    held.grow(w.approx_bytes())?;
    let d = sets.dirty_metered(Candidates::new(), res, &mut held)?;
    let committed = c.and_not(&w);
    let committed_len = committed.len();
    held.grow(committed.approx_bytes())?;
    drop(c);
    drop(w);
    let dirty = committed.and(&d);
    held.grow(dirty.approx_bytes())?;
    let meets = |get: &dyn Fn(ColumnId) -> Value| {
        s.conds
            .iter()
            .all(|c| c.matches(&plan.code(c.at(), &get(plan.column(c.at())))))
    };
    let mut exact = committed.and_not(&d);
    let mut exact_bytes = exact.approx_bytes();
    held.grow(exact_bytes)?;
    drop(committed);
    drop(d);
    let (rechecked, mut passed) = (dirty.len(), 0_u64);
    if !dirty.is_empty() {
        const RECHECK_CHUNK: usize = 4_096;
        let src = rows()?;
        let at = |c: ColumnId| plan.columns.binary_search(&c).expect("a condition column");
        let mut chunk = Vec::with_capacity(RECHECK_CHUNK);
        let mut iter = dirty.iter().map(RowId::new);
        loop {
            chunk.clear();
            chunk.extend(iter.by_ref().take(RECHECK_CHUNK));
            if chunk.is_empty() {
                break;
            }
            res.check_cancel()?;
            let batch = src.columns(read_ts, &chunk, table, &plan.columns)?;
            for (j, id) in batch.row_ids.iter().enumerate() {
                if meets(&|c| batch.columns[at(c)].get(j)) {
                    exact.insert(id.sequence);
                    passed += 1;
                }
            }
            let now_bytes = exact.approx_bytes();
            if now_bytes > exact_bytes {
                held.grow(now_bytes - exact_bytes)?;
                exact_bytes = now_bytes;
            }
        }
    }
    drop(dirty);
    // Keep only `exact` reserved while materializing `ids` so transient bitmaps do not double-bill.
    drop(held);
    let mut exact_held = Reservation::new(res);
    exact_held.grow(exact.approx_bytes())?;
    let ids = collect_row_ids_metered(&exact, res)?;
    drop(exact);
    drop(exact_held);
    let mut own_matched: Vec<(RowId, &Row)> = Vec::new();
    for (idx, o) in own.iter().enumerate() {
        if (idx & 0xff) == 0 {
            res.check_cancel()?;
        }
        if let Some(row) = o.row
            && meets(&|c| row.slot(table, c).clone())
        {
            own_matched.push((o.id, row));
        }
    }
    Ok(ScanRows {
        ids,
        own: own_matched,
        committed: committed_len,
        rechecked,
        passed,
    })
}

/// Conservative committed candidate row IDs for `Txn::facet_candidates` over segmented indexes.
pub fn facet_candidates_segmented(
    plan: &FacetPlan,
    sets: &SegmentFacetSets<'_, '_>,
    r: &FacetRequest,
    own: &[OwnRow<'_>],
    res: &dyn Resources,
) -> Result<Vec<RowId>> {
    res.check_cancel()?;
    let mut held = Reservation::new(res);
    let reach = match sets.reach(r, res, &mut held)? {
        Some(reach) => reach,
        None => {
            let first = *plan.positions.keys().next().expect("at least one position");
            let mut all = sets.roots[&first.index].live_rows_at_upper();
            let mut all_bytes = all.approx_bytes();
            held.grow(all_bytes)?;
            for c in plan.positions.keys() {
                res.check_cancel()?;
                let d = sets.roots[&c.index].dirty_after(usize::from(c.position), sets.read_ts);
                let d_bytes = d.approx_bytes();
                if d_bytes > 0 {
                    held.grow(d_bytes)?;
                }
                all.or_assign(&d);
                drop(d);
                if d_bytes > 0 {
                    held.shrink(d_bytes);
                }
                let next_bytes = all.approx_bytes();
                if next_bytes > all_bytes {
                    held.grow(next_bytes - all_bytes)?;
                } else if all_bytes > next_bytes {
                    held.shrink(all_bytes - next_bytes);
                }
                all_bytes = next_bytes;
            }
            all
        }
    };
    let w = own_set(own);
    let w_bytes = w.approx_bytes();
    held.grow(w_bytes)?;
    let committed = reach.and_not(&w);
    let committed_bytes = committed.approx_bytes();
    held.grow(committed_bytes)?;
    drop(reach);
    drop(w);
    if held.bytes() > committed_bytes {
        held.shrink(held.bytes() - committed_bytes);
    }
    collect_row_ids_metered(&committed, res)
}

fn collect_row_ids_metered(bm: &Candidates, res: &dyn Resources) -> Result<Vec<RowId>> {
    let n = usize::try_from(bm.len()).unwrap_or(usize::MAX);
    let bytes = n.saturating_mul(std::mem::size_of::<RowId>());
    let mut held = rizzdb_core::ctx::Reservation::new(res);
    if bytes > 0 {
        held.grow(bytes)?;
    }
    let mut ids = Vec::with_capacity(n.min(4096));
    for (idx, seq) in bm.iter().enumerate() {
        if (idx & 0xfff) == 0 {
            res.check_cancel()?;
        }
        ids.push(RowId::new(seq));
    }
    Ok(ids)
}

/// Plan-time estimate for `Txn::bitmap_estimate` over segmented bitmap indexes.
pub fn bitmap_estimate_segmented(
    roots: &SegmentFacetRoots,
    s: &BitmapScan,
    read_ts: Timestamp,
    own: &[OwnRow<'_>],
) -> Result<Option<Estimate>> {
    let mut smallest: Option<u64> = None;
    for c in &s.conds {
        let card = roots[&c.index].select_cardinality(c, read_ts)?;
        smallest = Some(match smallest {
            Some(prev) => prev.min(card),
            None => card,
        });
    }
    let Some(smallest) = smallest else {
        return Ok(None);
    };
    let own = own.len() as u64;
    Ok(Some(Estimate {
        candidates: smallest + own,
        rows: rows_bound_segmented(roots, read_ts) + own,
    }))
}

/// Plan-time estimate for `Txn::facet_candidates_estimate` over segmented bitmap indexes.
pub fn facet_candidates_estimate_segmented(
    plan: &FacetPlan,
    roots: &SegmentFacetRoots,
    r: &FacetRequest,
    read_ts: Timestamp,
    own: &[OwnRow<'_>],
) -> Result<Estimate> {
    let rows = rows_bound_segmented(roots, read_ts);
    let mut cards: BTreeMap<(IndexColumn, usize), u64> = BTreeMap::new();
    for (idx, c) in r.filters.iter().chain(&r.selections).enumerate() {
        let card = roots[&c.index].select_cardinality(c, read_ts)?;
        cards.insert((c.at(), idx), card);
    }
    let bound = |skip: Option<ColumnId>| -> u64 {
        r.filters
            .iter()
            .enumerate()
            .chain(
                r.selections
                    .iter()
                    .enumerate()
                    .map(|(j, c)| (r.filters.len() + j, c))
                    .filter(|(_, s)| Some(plan.column(s.at())) != skip),
            )
            .map(|(idx, c)| cards[&(c.at(), idx)])
            .min()
            .unwrap_or(rows)
            .min(r.rows.as_ref().map_or(u64::MAX, Candidates::len))
    };
    let selected: BTreeSet<ColumnId> = r.selections.iter().map(|s| plan.column(s.at())).collect();
    let sum: u64 = r
        .counts
        .iter()
        .map(|c| plan.column(*c))
        .filter(|c| selected.contains(c))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(Some)
        .chain(std::iter::once(None))
        .map(bound)
        .sum();
    let own = own.len() as u64;
    Ok(Estimate {
        candidates: sum.min(rows) + own,
        rows: rows + own,
    })
}

fn rows_bound_segmented(roots: &SegmentFacetRoots, read_ts: Timestamp) -> u64 {
    roots
        .values()
        .map(|snap| snap.rows_upper_bound(read_ts))
        .min()
        .unwrap_or(0)
}
