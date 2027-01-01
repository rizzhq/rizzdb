//! Filtered facet counts over a table's bitmap indexes, as one engine call (docs/internals/indexes-and-segments.md).
//!
//! A request has **filters** (applied to every count, the counted column's own included) and
//! **selections** (AND across columns, OR of values within one, each left out of its own
//! column's counts: disjunctive facets); `matched` counts the rows under all of them. The
//! answer is exact at the transaction's snapshot with its writes overlaid: rows outside
//! `X = W ∪ ⋃ D` are counted from the captured bitmaps alone (ADR-0008: outside D a row's bit
//! is its value at every covered snapshot), the committed rows of `X − W` that could count are
//! read once and evaluated, and the write set's rows `W` count only through their own images.
//!
//! Each condition or counted column addresses one **position** of a bitmap index
//! ([`IndexColumn`]; docs/internals/indexes-and-segments.md): `X` is `W` and the union of every involved position's D, each
//! involved index's root is captured once whatever its number of positions, and a rechecked or
//! own row is evaluated by band at a banded position (its code, `BitmapColumn::code_of`).

use std::collections::BTreeMap;

use rizzdb_core::{Batch, ColumnId, Result, RowId, TableDef, TableId};

use crate::index::merge_batch;
use crate::table::Projection;
use crate::txn::{Txn, WriteOp};
use rizzdb_index::facets::{
    BitmapScan, Estimate, FacetCounts, FacetPlan, FacetRequest, OwnRow, images,
};
use rizzdb_index::segment::eval::{
    SegmentFacetRoots, SegmentFacetSets, bitmap_estimate_segmented, bitmap_scan_segmented,
    facet_candidates_estimate_segmented, facet_candidates_segmented, facet_counts_segmented,
    facet_matched_rows_segmented,
};

/// The rows an ordered read with a filter takes: those of a bitmap scan, or a set of rows
/// (own writes included) that holds every row that passes the filter.
#[derive(Clone, Copy, Debug)]
pub enum Prefilter<'a> {
    /// The rows of a bitmap scan.
    Bitmap(&'a BitmapScan),
    /// A set of rows.
    Rows(&'a rizzdb_index::pbitmap::Candidates),
}

impl Txn<'_> {
    /// Returns the facet counts of `r` in one call (docs/internals/indexes-and-segments.md): per counted index its values'
    /// rows under every filter and every selection on another column, `matched` under all,
    /// exact at the snapshot with this transaction's writes overlaid (Invariant 1: equal to
    /// counting a scan of the snapshot), and `rows_fetched`.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` for an ordered index, an index of another table, a position the index
    /// does not have, a value its column's type does not admit (at a banded position: a band
    /// number outside `0..=len`), two selections on one position, one column through two
    /// positions (of two indexes), or a request naming no index; `NotCovered` for a dropped index or one that does not cover
    /// the snapshot after `EngineConfig::reattach_wait`; the catalog's and the read's errors.
    pub fn facet_counts_filtered(&self, r: &FacetRequest) -> Result<FacetCounts> {
        self.guarded(Some(r.table), || {
            self.facet_counts_filtered_unguarded(r, true)
        })
    }

    /// **Measurement and test only:** validates `r` as a facet request does (`facet_plan`) and
    /// drops the plan, so its cost is timed apart from the read. It skips the read guard (the
    /// plan reads only the snapshot's catalog): not an API for anything but that measurement.
    ///
    /// # Errors
    ///
    /// As [`Txn::facet_counts_filtered`]'s validation.
    #[doc(hidden)]
    pub fn facet_plan_only(&self, r: &FacetRequest) -> Result<()> {
        self.facet_plan(r)
            .map(|plan| drop(std::hint::black_box(plan)))
    }

    /// [`Txn::facet_counts_filtered`] without the re-attach wait: `NotCovered` at once (the
    /// automatic `Bitmap` path of `rizzdb_query::facets`, which then falls back to a scan).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`Txn::facet_counts_filtered`], `NotCovered` without waiting.
    pub fn try_facet_counts_filtered(&self, r: &FacetRequest) -> Result<FacetCounts> {
        self.guarded(Some(r.table), || {
            self.facet_counts_filtered_unguarded(r, false)
        })
    }

    /// Returns the exact visible row count of `table` in O(1) when a covered bitmap index has no
    /// dirty rows after `read_ts` and the transaction has no uncommitted writes on `table`; `None`
    /// otherwise so the caller falls back to a scan.
    ///
    /// # Errors
    ///
    /// `SnapshotTooOld` or storage read errors.
    pub fn try_table_live_count(&self, table: TableId) -> Result<Option<u64>> {
        if self.state.overlay.has_table(table) {
            return Ok(None);
        }
        self.guarded(Some(table), || {
            let version = self.effective_catalog_version();
            let cat = &self.catalog_view().catalog;
            let Some(def) = cat
                .live_indexes_of(version, table)
                .into_iter()
                .filter_map(|id| cat.index_def(version, id).ok())
                .find(|i| !i.bitmap_positions().is_empty())
                .cloned()
            else {
                return Ok(None);
            };
            let snap = match self.bitmap_capture(&def, false) {
                Ok(s) => s,
                Err(rizzdb_core::Error::NotCovered(_)) => return Ok(None),
                Err(e) => return Err(e),
            };
            if !snap.dirty_after(0, self.snapshot.read_ts).is_empty() {
                return Ok(None);
            }
            Ok(Some(snap.live_rows_at_upper().len()))
        })
    }

    /// The table's definition and the plan of `r` (`FacetPlan::new` with the snapshot's
    /// catalog): the table is looked up first, as before any index.
    fn facet_plan(&self, r: &FacetRequest) -> Result<(TableDef, FacetPlan)> {
        let version = self.effective_catalog_version();
        let table = self.table_def_unguarded(r.table)?;
        let plan = FacetPlan::new(&table, r, &|i| {
            self.catalog_view().catalog.index_def(version, i).cloned()
        })?;
        Ok((std::sync::Arc::unwrap_or_clone(table), plan))
    }

    /// [`Txn::facet_counts_filtered`]; `wait`: the forced form waits for a re-attach after a
    /// failure (`reattach_wait`), the `try_` form does not.
    pub(crate) fn facet_counts_filtered_unguarded(
        &self,
        r: &FacetRequest,
        wait: bool,
    ) -> Result<FacetCounts> {
        let (table, plan) = self.facet_plan(r)?;
        // One root per involved index, each covering `read_ts` (docs/internals/indexes-and-segments.md: no common
        // commit needed); `F` and each selection's set.
        let stmt = self.statement();
        let sets = self.facet_sets(&plan, r, wait, stmt.get())?;
        let mut own_budget = rizzdb_core::ReadBudget::new(stmt.clone());
        let own_resolved = self.own_rows_for_plan(r.table, &plan, &mut own_budget)?;
        let own: Vec<OwnRow<'_>> = own_resolved
            .iter()
            .map(|(id, row)| OwnRow {
                id: *id,
                row: row.as_deref(),
            })
            .collect();
        let counts = facet_counts_segmented::<crate::table::ReaderSource>(
            &plan,
            &sets,
            r,
            &table,
            self.snapshot.read_ts,
            &own,
            &|| {
                Ok(std::sync::Arc::new(crate::table::ReaderSource(
                    self.reader_of(r.table),
                    stmt.clone(),
                )))
            },
            stmt.get(),
        )?;
        // After the recheck read, as before: a failed read counts nothing.
        self.count_index_scan(0, counts.rows_fetched, 0);
        Ok(counts)
    }
}

impl Txn<'_> {
    /// Captures every involved snapshot of `plan` (`wait`: waits for initial build if any) and
    /// builds `F` and the selections' sets.
    fn facet_sets<'p, 'r>(
        &self,
        plan: &'p FacetPlan,
        r: &FacetRequest,
        wait: bool,
        res: &'r dyn rizzdb_core::ctx::Resources,
    ) -> Result<SegmentFacetSets<'p, 'r>> {
        let mut roots = BTreeMap::new();
        #[cfg(feature = "testing")]
        let hook = self.engine.config.test.facet_capture.as_ref();
        for (i, def) in plan.indexes() {
            #[cfg(feature = "testing")]
            if let Some(hook) = hook {
                hook.run(*i, crate::testing::FacetCapture::Before);
            }
            roots.insert(*i, self.bitmap_capture(def, wait)?);
            self.engine
                .reps
                .index_stats
                .facet_root_captures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "testing")]
            if let Some(hook) = hook {
                hook.run(*i, crate::testing::FacetCapture::After);
            }
        }
        SegmentFacetSets::new(plan, r, roots, self.snapshot.read_ts, res)
    }

    /// The write set's active rows of `t` (both in-memory and spilled, `docs/internals/mvcc-and-transactions.md`), ascending,
    /// with their images (`None`: deleted).
    fn own_rows_cow(
        &self,
        t: TableId,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<Vec<(RowId, Option<std::borrow::Cow<'_, rizzdb_core::Row>>)>> {
        let mut iter = self.state.overlay.table_iter(t)?;
        let mut out = Vec::new();
        let mut seen = 0usize;
        while let Some((id, op)) = iter.next_entry()? {
            if (seen & 0xff) == 0 {
                self.check_cancel()?;
            }
            seen += 1;
            let row = match op {
                std::borrow::Cow::Borrowed(
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                ) => Some(std::borrow::Cow::Borrowed(row)),
                std::borrow::Cow::Owned(
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                ) => Some(std::borrow::Cow::Owned(row)),
                _ => None,
            };
            let entry_bytes = 64usize.saturating_add(match &row {
                Some(std::borrow::Cow::Owned(r)) => rizzdb_core::query_memory::row_entry_bytes(r),
                _ => 0,
            });
            budget.grow(entry_bytes)?;
            out.push((id, row));
        }
        Ok(out)
    }

    /// Like [`Self::own_rows_cow`], resolving any out-of-row blobs on columns referenced by `plan`
    /// (zero cloning when no own row holds a blob on those columns and the table is unspilled).
    fn own_rows_for_plan(
        &self,
        t: TableId,
        plan: &FacetPlan,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<Vec<(RowId, Option<std::borrow::Cow<'_, rizzdb_core::Row>>)>> {
        let cols: Vec<ColumnId> = plan
            .indexes()
            .values()
            .flat_map(|def| def.bitmap_positions().iter().map(|p| p.column))
            .collect();
        let reader = self.engine.blob_reader.as_ref();
        let mut iter = self.state.overlay.table_iter(t)?;
        let mut out = Vec::new();
        let mut seen = 0usize;
        while let Some((id, op)) = iter.next_entry()? {
            if (seen & 0xff) == 0 {
                self.check_cancel()?;
            }
            seen += 1;
            let row = match op {
                std::borrow::Cow::Borrowed(
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                ) => {
                    let resolved =
                        crate::blobs::resolve_row_slots_budgeted(row, &cols, reader, budget)?;
                    if matches!(resolved, std::borrow::Cow::Owned(_)) {
                        budget.grow(rizzdb_core::query_memory::row_entry_bytes(row))?;
                    }
                    Some(resolved)
                }
                std::borrow::Cow::Owned(
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                ) => {
                    budget.grow(rizzdb_core::query_memory::row_entry_bytes(&row))?;
                    Some(std::borrow::Cow::Owned(
                        crate::blobs::resolve_row_slots_budgeted(&row, &cols, reader, budget)?
                            .into_owned(),
                    ))
                }
                _ => None,
            };
            budget.grow(64)?;
            out.push((id, row));
        }
        Ok(out)
    }

    /// Returns the rows whose values meet every condition of `s` (docs/internals/indexes-and-segments.md), as a
    /// batch of `columns` (table columns, in this order), `RowId` order, at the snapshot with
    /// this transaction's writes overlaid (Invariant 1: the rows a filtered scan returns).
    /// Rows of `C − ⋃D − W` are exact; those of `(C ∩ ⋃D) − W` are rechecked with one
    /// `multi_get` of the condition columns; the write set's rows are taken from their own
    /// images. The values come from the table's store (as [`Txn::index_scan`]; ADR-0035
    /// decision 6).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`Txn::facet_counts_filtered`] for the conditions (an empty `conds` names no index);
    /// `NotCovered` after `reattach_wait`.
    pub fn bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.guarded(Some(s.table), || {
            self.bitmap_scan_unguarded(s, columns, &[], true)
        })
    }

    /// [`Txn::bitmap_scan`] without the re-attach wait (the automatic planner).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`Txn::bitmap_scan`], `NotCovered` without waiting.
    pub fn try_bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.guarded(Some(s.table), || {
            self.bitmap_scan_unguarded(s, columns, &[], false)
        })
    }

    /// Like [`Txn::try_bitmap_scan`], also pushing typed JSON path projections (`json_projs`)
    /// down to shredded column storage.
    ///
    /// # Errors
    ///
    /// As [`Txn::try_bitmap_scan`], plus JSON extraction errors.
    pub fn try_bitmap_scan_with_json(
        &self,
        s: &BitmapScan,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        self.guarded(Some(s.table), || {
            self.bitmap_scan_unguarded(s, columns, json_projs, false)
        })
    }

    fn bitmap_scan_unguarded(
        &self,
        s: &BitmapScan,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
        wait: bool,
    ) -> Result<Batch> {
        let r = s.as_request();
        let (table, plan) = self.facet_plan(&r)?;
        let stmt = self.statement();
        let sets = self.facet_sets(&plan, &r, wait, stmt.get())?;
        let mut own_budget = rizzdb_core::ReadBudget::new(stmt.clone());
        let own_resolved = self.own_rows_for_plan(s.table, &plan, &mut own_budget)?;
        let own: Vec<OwnRow<'_>> = own_resolved
            .iter()
            .map(|(id, row)| OwnRow {
                id: *id,
                row: row.as_deref(),
            })
            .collect();
        let scan = bitmap_scan_segmented::<crate::table::ReaderSource>(
            &plan,
            &sets,
            s,
            &table,
            self.snapshot.read_ts,
            &own,
            &|| {
                Ok(std::sync::Arc::new(crate::table::ReaderSource(
                    self.reader_of(s.table),
                    stmt.clone(),
                )))
            },
            stmt.get(),
        )?;
        // The columns (and shredded JSON path projections), from the table's store.
        let authority = self.reader_of(s.table);
        let mut fetch_budget = rizzdb_core::ReadBudget::new(stmt.clone());
        let fetched = self.fetch_from_store_with_json_budgeted(
            &*authority,
            &table,
            &scan.ids,
            columns,
            json_projs,
            &mut fetch_budget,
        )?;
        self.count_index_scan(
            usize::try_from(scan.committed).unwrap_or(usize::MAX),
            usize::try_from(scan.rechecked).unwrap_or(usize::MAX),
            usize::try_from(scan.rechecked - scan.passed).unwrap_or(usize::MAX),
        );
        crate::index::merge_batch_with_json(
            fetched,
            &scan.own,
            &table,
            columns,
            json_projs,
            self.engine.blob_reader.as_ref(),
            &mut fetch_budget,
        )
    }

    /// The captured snapshots of `plan` without waiting, each counted in
    /// `IndexStats::estimate_captures`; `None` if one does not cover the snapshot now.
    fn estimate_roots(&self, plan: &FacetPlan) -> Option<SegmentFacetRoots> {
        let mut roots = BTreeMap::new();
        for (i, def) in plan.indexes() {
            let root = self.bitmap_capture(def, false).ok()?;
            self.engine
                .reps
                .index_stats
                .estimate_captures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            roots.insert(*i, root);
        }
        Some(roots)
    }

    /// Returns the upper bound of [`Txn::bitmap_scan`]'s rows: the smallest condition's
    /// cardinality (the sum of its values' bitmaps) in the captured roots plus the write set's
    /// rows of the table, with the table's rows bound (the selectivity rule's denominator);
    /// `None` if an index does not cover the snapshot now (no wait) or the scan is invalid.
    /// O(conditions × values).
    pub fn bitmap_estimate(&self, s: &BitmapScan) -> Option<Estimate> {
        let plan = self.facet_plan(&s.as_request()).map(|(_, plan)| plan);
        let plan = FacetPlan::of_estimate(plan, "bitmap_estimate of an invalid scan")?;
        let roots = self.estimate_roots(&plan)?;
        let mut own_budget = rizzdb_core::ReadBudget::new(self.statement());
        let own_buf = self.own_rows_cow(s.table, &mut own_budget).ok()?;
        let own: Vec<OwnRow<'_>> = own_buf
            .iter()
            .map(|(id, row)| OwnRow {
                id: *id,
                row: row.as_deref(),
            })
            .collect();
        bitmap_estimate_segmented(&roots, s, self.snapshot.read_ts, &own)
            .ok()
            .flatten()
    }

    /// Returns a conservative `Candidates` superset of committed `RowId` sequences matching `s`
    /// (never false negatives; dirty rows remain included for the caller's row predicate), or
    /// `None` if any index in `s` does not cover the snapshot now (non-blocking).
    pub(crate) fn bitmap_prefilter(
        &self,
        s: &BitmapScan,
    ) -> Result<Option<(rizzdb_index::pbitmap::Candidates, rizzdb_core::ReadBudget)>> {
        Ok(self.bitmap_prefilter_with_dirty(s)?.map(|(c, _, b)| (c, b)))
    }

    /// Like [`Txn::bitmap_prefilter`], also returning the union of dirty rows across every
    /// involved bitmap position: committed rows in `candidates \ dirty` are exact matches of `s`
    /// at this snapshot (`ADR-0008`) and need no row-store recheck for `s`.
    /// The rows `p` lets an ordered read take, and of those the ones whose committed version
    /// the bitmap indexes may not describe (`None`: not known, so every row is fetched).
    #[allow(clippy::type_complexity)]
    pub(crate) fn prefilter_rows<'p>(
        &self,
        p: Prefilter<'p>,
    ) -> Result<
        Option<(
            std::borrow::Cow<'p, rizzdb_index::pbitmap::Candidates>,
            Option<rizzdb_index::pbitmap::Candidates>,
            Option<rizzdb_core::ReadBudget>,
        )>,
    > {
        match p {
            Prefilter::Bitmap(s) => Ok(self
                .bitmap_prefilter_with_dirty(s)?
                .map(|(c, d, b)| (std::borrow::Cow::Owned(c), Some(d), Some(b)))),
            Prefilter::Rows(c) => Ok(Some((
                std::borrow::Cow::Borrowed(c),
                Some(rizzdb_index::pbitmap::Candidates::new()),
                None,
            ))),
        }
    }

    pub(crate) fn bitmap_prefilter_with_dirty(
        &self,
        s: &BitmapScan,
    ) -> Result<
        Option<(
            rizzdb_index::pbitmap::Candidates,
            rizzdb_index::pbitmap::Candidates,
            rizzdb_core::ReadBudget,
        )>,
    > {
        let r = s.as_request();
        let (_, plan) = match self.facet_plan(&r) {
            Ok(p) => p,
            Err(rizzdb_core::Error::NotCovered(_) | rizzdb_core::Error::UnknownIndex { .. }) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let stmt = self.statement();
        let sets = match self.facet_sets(&plan, &r, false, stmt.get()) {
            Ok(s) => s,
            Err(rizzdb_core::Error::NotCovered(_) | rizzdb_core::Error::UnknownIndex { .. }) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let Some((c, d, held)) = sets.into_filter_candidates_and_dirty(stmt.get())? else {
            return Ok(None);
        };
        let bytes = c.approx_bytes().saturating_add(d.approx_bytes());
        drop(held);
        let mut budget = rizzdb_core::ReadBudget::new(stmt);
        budget.grow(bytes)?;
        Ok(Some((c, d, budget)))
    }

    /// Returns the `Fetch` facet path's candidates: the visible rows of `⋃_c E_c ∪ E_all`
    /// (every row once, a superset of the rows any count or `matched` of `r` can take), as a
    /// batch of `columns`, `RowId` order: the committed versions of the write set's rows are
    /// left out and every own image (insert, update, patch) is added. No recheck: the caller
    /// evaluates every filter, selection and residual on the fetched columns, so `columns` must
    /// hold the condition columns. With no condition in some `E`, every visible row.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`Txn::facet_counts_filtered`].
    pub fn facet_candidates(&self, r: &FacetRequest, columns: &[ColumnId]) -> Result<Batch> {
        self.guarded(Some(r.table), || {
            self.facet_candidates_unguarded(r, columns, true)
        })
    }

    /// [`Txn::facet_candidates`] without the re-attach wait: `NotCovered` at once (the
    /// automatic `Fetch` path of `rizzdb_query::facets`, which then falls back to a scan).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`Txn::facet_candidates`], `NotCovered` without waiting.
    pub fn try_facet_candidates(&self, r: &FacetRequest, columns: &[ColumnId]) -> Result<Batch> {
        self.guarded(Some(r.table), || {
            self.facet_candidates_unguarded(r, columns, false)
        })
    }

    fn facet_candidates_unguarded(
        &self,
        r: &FacetRequest,
        columns: &[ColumnId],
        wait: bool,
    ) -> Result<Batch> {
        {
            let (table, plan) = self.facet_plan(r)?;
            plan.debug_assert_fetches_conditions(r, columns);
            let stmt = self.statement();
            let sets = self.facet_sets(&plan, r, wait, stmt.get())?;
            let mut own_budget = rizzdb_core::ReadBudget::new(stmt.clone());
            let own_buf = self.own_rows_cow(r.table, &mut own_budget)?;
            let own: Vec<OwnRow<'_>> = own_buf
                .iter()
                .map(|(id, row)| OwnRow {
                    id: *id,
                    row: row.as_deref(),
                })
                .collect();
            let ids = facet_candidates_segmented(&plan, &sets, r, &own, stmt.get())?;
            // Bits are a superset: a candidate not visible at `read_ts` is skipped.
            let authority = self.reader_of(r.table);
            let mut budget = rizzdb_core::ReadBudget::new(stmt.clone());
            let mut out: Option<Batch> = None;
            let chunk_len = self.engine.work_batch().max(1);
            for part in ids.chunks(chunk_len) {
                self.check_cancel()?;
                budget.grow(0)?;
                let batch = authority
                    .multi_get(
                        self.snapshot.read_ts,
                        part,
                        Projection::Columns {
                            def: &table,
                            columns,
                        },
                        crate::table::ReadCache::Fill,
                        Some(&stmt),
                    )?
                    .into_batch()
                    .expect("a projected read");
                let bytes = rizzdb_core::query_memory::batch_bytes(&batch);
                if bytes > 0 {
                    budget.grow(bytes)?;
                }
                match &mut out {
                    None => out = Some(batch),
                    Some(dst) => {
                        let n = batch.row_ids.len();
                        dst.row_ids.extend_from_slice(&batch.row_ids);
                        for (col, src) in dst.columns.iter_mut().zip(&batch.columns) {
                            col.append(src, 0..n);
                        }
                    }
                }
            }
            let committed = out.unwrap_or_else(|| Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(table.columns[c.index()].data_type))
                    .collect(),
            });
            let own = images(&own);
            self.count_index_scan(ids.len(), 0, 0);
            merge_batch(
                committed,
                &own,
                &table,
                columns,
                self.engine.blob_reader.as_ref(),
                &mut budget,
            )
        }
    }

    /// Returns the sorted candidate [`RowId`]s for the `Fetch` facet path (committed superset
    /// unioned with this transaction's live writes on `r.table`) without reading row payloads,
    /// enabling callers to stream row fetches in bounded chunks.
    ///
    /// # Errors
    ///
    /// As [`Txn::facet_candidates`] (`wait == true`) or [`Txn::try_facet_candidates`] (`wait == false`).
    pub fn facet_candidate_ids(&self, r: &FacetRequest, wait: bool) -> Result<Vec<RowId>> {
        self.guarded(Some(r.table), || {
            let (_table, plan) = self.facet_plan(r)?;
            let stmt = self.statement();
            let sets = self.facet_sets(&plan, r, wait, stmt.get())?;
            let mut own_budget = rizzdb_core::ReadBudget::new(stmt.clone());
            let own_buf = self.own_rows_cow(r.table, &mut own_budget)?;
            let own: Vec<OwnRow<'_>> = own_buf
                .iter()
                .map(|(id, row)| OwnRow {
                    id: *id,
                    row: row.as_deref(),
                })
                .collect();
            let mut ids = facet_candidates_segmented(&plan, &sets, r, &own, stmt.get())?;
            let own_live = images(&own);
            if !own_live.is_empty() {
                let mut budget = rizzdb_core::ReadBudget::new(stmt.clone());
                budget.grow(
                    ids.len()
                        .saturating_add(own_live.len())
                        .saturating_mul(std::mem::size_of::<RowId>()),
                )?;
                ids.reserve(own_live.len());
                for (id, _) in own_live {
                    ids.push(id);
                }
                ids.sort_unstable();
                ids.dedup();
            }
            self.count_index_scan(ids.len(), 0, 0);
            Ok(ids)
        })
    }

    /// Returns the rows `r` matches, as a set of row sequences, without reading them: the
    /// captured bitmaps' answer, with the rows changed since their capture rechecked by value
    /// (as [`Txn::facet_counts_filtered`]'s `matched`, whose count is this set's size). `None`
    /// if this transaction has writes on the table (their images are not in a set of committed
    /// rows) or `r` has no condition. Does not wait for a re-attach.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`Txn::try_facet_counts_filtered`].
    pub fn try_facet_matched_rows(
        &self,
        r: &FacetRequest,
    ) -> Result<Option<rizzdb_index::pbitmap::Candidates>> {
        if self.state.overlay.has_table(r.table) {
            return Ok(None);
        }
        self.guarded(Some(r.table), || {
            let (table, plan) = self.facet_plan(r)?;
            let stmt = self.statement();
            let sets = self.facet_sets(&plan, r, false, stmt.get())?;
            let Some((rows, rechecked)) =
                facet_matched_rows_segmented::<crate::table::ReaderSource>(
                    &plan,
                    &sets,
                    r,
                    &table,
                    self.snapshot.read_ts,
                    &|| {
                        Ok(std::sync::Arc::new(crate::table::ReaderSource(
                            self.reader_of(r.table),
                            stmt.clone(),
                        )))
                    },
                    self.statement().get(),
                )?
            else {
                return Ok(None);
            };
            self.count_index_scan(0, rechecked, 0);
            Ok(Some(rows))
        })
    }

    /// Returns the upper bound of [`Txn::facet_candidates`]' rows, `min(rows, Σ over the
    /// distinct E_c and E_all of their smallest condition's cardinality) + |W|` (an `E`
    /// without a condition counts every row; an `E_c` whose column has no selection equals
    /// `E_all` and is counted once); `None` if an index does not cover the snapshot now (no
    /// wait) or the request is invalid.
    pub fn facet_candidates_estimate(&self, r: &FacetRequest) -> Option<Estimate> {
        let plan = self.facet_plan(r).map(|(_, plan)| plan);
        let plan = FacetPlan::of_estimate(plan, "facet_candidates_estimate of an invalid request")?;
        let roots = self.estimate_roots(&plan)?;
        let mut own_budget = rizzdb_core::ReadBudget::new(self.statement());
        let own_buf = self.own_rows_cow(r.table, &mut own_budget).ok()?;
        let own: Vec<OwnRow<'_>> = own_buf
            .iter()
            .map(|(id, row)| OwnRow {
                id: *id,
                row: row.as_deref(),
            })
            .collect();
        facet_candidates_estimate_segmented(&plan, &roots, r, self.snapshot.read_ts, &own).ok()
    }
}
