//! Phase 24 (ADR 0032): filtered facet counts over a table's single-column bitmap indexes, as
//! one engine call (spec "Filtered counts").
//!
//! A request has **filters** (applied to every count, the counted column's own included) and
//! **selections** (AND across columns, OR of values within one, each left out of its own
//! column's counts: disjunctive facets); `matched` counts the rows under all of them. The
//! answer is exact at the transaction's snapshot with its writes overlaid: rows outside
//! `X = W ∪ ⋃ D` are counted from the captured bitmaps alone (ADR 0008: outside D a row's bit
//! is its value at every covered snapshot), the committed rows of `X − W` that could count are
//! read once and evaluated, and the write set's rows `W` count only through their own images.

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{
    Batch, ColumnId, Error, IndexDef, IndexId, ProjectionDef, Result, Row, RowId, TableId, Value,
};

use crate::index::{IndexRoot, merge_batch};
use crate::pbitmap::Candidates;
use crate::root::LiveRoot;
use crate::table::Projection;
use crate::txn::{Txn, WriteOp};

/// One column's condition: rows whose value in the index's column is any of `values` (OR).
/// An empty `values` selects nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FacetSelect {
    /// A bitmap index of the request's table.
    pub index: IndexId,
    /// The values (OR).
    pub values: Vec<Value>,
}

/// A filtered, disjunctive facet request on one table (ADR 0032 decision 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FacetRequest {
    /// The table.
    pub table: TableId,
    /// Conditions applied to every counted column, its own included (spec review round 1,
    /// M2), and to `matched`.
    pub filters: Vec<FacetSelect>,
    /// Conditions ANDed across columns, at most one per index; a counted column's counts
    /// leave out the selection on its own column (disjunctive), `matched` takes all.
    pub selections: Vec<FacetSelect>,
    /// The indexes whose values are counted.
    pub counts: Vec<IndexId>,
}

/// The answer to a [`FacetRequest`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FacetCounts {
    /// Rows under every filter and selection.
    pub matched: usize,
    /// Per counted index, in request order: `(value, rows)` in value order, no zeros.
    pub columns: Vec<Vec<(Value, usize)>>,
    /// Committed rows read for rechecks, `|R − W|` (exit 2): never a clean row, never a row of
    /// the write set.
    pub rows_fetched: usize,
}

/// A conjunction of bitmap conditions on one table (ADR 0032 decision 4): rows whose value
/// meets every condition (each an OR of values on one index).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapScan {
    /// The table.
    pub table: TableId,
    /// At least one condition, ANDed.
    pub conds: Vec<FacetSelect>,
}

impl BitmapScan {
    /// The conditions as a facet request's filters (the same validation).
    fn as_request(&self) -> FacetRequest {
        FacetRequest {
            table: self.table,
            filters: self.conds.clone(),
            selections: Vec::new(),
            counts: Vec::new(),
        }
    }
}

/// Phase 24 (item 8b): a plan-time estimate from the roots one call captures: the read's
/// candidates and the table's rows, both upper bounds at the snapshot (review of items 6a–6c,
/// M2: never a cap on a later read, which captures its own roots).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    /// The read's candidates (rows it can return or fetch), own writes included.
    pub candidates: u64,
    /// The table's rows: the smallest total of a captured index's bitmap lengths (every row
    /// visible at a covered snapshot has a bit in every index, ADR 0008) plus the write set's
    /// rows of the table.
    pub rows: u64,
}

fn invalid(message: String) -> Error {
    Error::InvalidQuery { message }
}

/// A set of rows, or every row (`None`, a request with no condition).
type Set = Option<Candidates>;

fn and_set(a: Set, b: &Candidates) -> Set {
    Some(match a {
        None => b.clone(),
        Some(a) => a.and(b),
    })
}

/// A validated request: per involved index its definition and column, per condition its
/// index and values.
struct Plan {
    /// Every involved index (filters, selections, counts), once.
    indexes: BTreeMap<IndexId, IndexDef>,
    /// The involved columns, ascending (the recheck's projection).
    columns: Vec<ColumnId>,
}

impl Plan {
    fn column(&self, i: IndexId) -> ColumnId {
        self.indexes[&i].bitmap_column()
    }
}

impl Txn<'_> {
    /// Phase 24 (ADR 0032): the facet counts of `r` in one call: per counted index its values'
    /// rows under every filter and every selection on another column, `matched` under all,
    /// exact at the snapshot with this transaction's writes overlaid (Invariant 1: equal to
    /// counting a scan of the snapshot), and `rows_fetched` (spec "Filtered counts").
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` for an ordered index, an index of another table, a value its column's
    /// type does not admit, two selections on one index, two indexes on one column, or a
    /// request naming no index; `NotCovered` for a dropped index or one that does not cover
    /// the snapshot after `EngineConfig::reattach_wait`; the catalog's and the read's errors.
    pub fn facet_counts_filtered(&self, r: &FacetRequest) -> Result<FacetCounts> {
        self.guarded(Some(r.table), || {
            self.facet_counts_filtered_unguarded(r, true)
        })
    }

    /// [`Txn::facet_counts_filtered`] without the re-attach wait: `NotCovered` at once (the
    /// automatic `Bitmap` path of `nexdb_query::facets`, which then falls back to a scan).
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

    /// The checks of spec "Errors": every index is a bitmap index of the request's table at
    /// the snapshot, every value admitted by its column's type, at most one selection per
    /// index, at most one index per column, and at least one index.
    fn facet_plan(&self, r: &FacetRequest) -> Result<Plan> {
        let version = self.snapshot.catalog_version;
        let table = self.table_def_unguarded(r.table)?;
        let mut indexes: BTreeMap<IndexId, IndexDef> = BTreeMap::new();
        let mut by_column: BTreeMap<ColumnId, IndexId> = BTreeMap::new();
        let all = r
            .filters
            .iter()
            .chain(&r.selections)
            .map(|s| (s.index, Some(&s.values)))
            .chain(r.counts.iter().map(|i| (*i, None)));
        for (i, values) in all {
            let def = self.catalog.catalog.index_def(version, i)?.clone();
            if def.is_ordered() {
                return Err(invalid(format!(
                    "index {:?} is an ordered index, not a bitmap index",
                    def.name
                )));
            }
            if def.table != r.table {
                return Err(invalid(format!(
                    "index {:?} is not an index of table {:?}",
                    def.name, table.name
                )));
            }
            let column = def.bitmap_column();
            if let Some(values) = values {
                let data_type = table.columns[column.index()].data_type;
                if let Some(v) = values.iter().find(|v| !data_type.admits(v)) {
                    return Err(invalid(format!(
                        "{v:?} is not a value of column {:?} (index {:?})",
                        table.columns[column.index()].name,
                        def.name
                    )));
                }
            }
            match by_column.insert(column, i) {
                Some(other) if other != i => {
                    return Err(invalid(format!(
                        "two indexes on column {:?} in one facet request",
                        table.columns[column.index()].name
                    )));
                }
                _ => {}
            }
            indexes.insert(i, def);
        }
        let mut selected = BTreeSet::new();
        if let Some(s) = r.selections.iter().find(|s| !selected.insert(s.index)) {
            return Err(invalid(format!(
                "two selections on index {:?}",
                indexes[&s.index].name
            )));
        }
        if indexes.is_empty() {
            return Err(invalid("a facet request names no index".to_owned()));
        }
        Ok(Plan {
            indexes,
            columns: by_column.into_keys().collect(),
        })
    }

    /// [`Txn::facet_counts_filtered`]; `wait`: the forced form waits for a re-attach after a
    /// failure (`reattach_wait`), the `try_` form does not.
    pub(crate) fn facet_counts_filtered_unguarded(
        &self,
        r: &FacetRequest,
        wait: bool,
    ) -> Result<FacetCounts> {
        let plan = self.facet_plan(r)?;
        // One root per involved index, each covering `read_ts` (ADR 0032 decision 3: no common
        // commit needed); `F` and each selection's set.
        let sets = self.facet_sets(&plan, r, wait)?;
        let roots = &sets.roots;
        // W, and X = W ∪ ⋃ D over every involved index.
        let own = self.own_of(r.table);
        let mut w = Candidates::new();
        for (id, _) in &own {
            w.insert(id.sequence);
        }
        let x = roots.values().fold(w.clone(), |x, root| {
            x.or(&Candidates::or_of([&root.position(0).dirty]))
        });
        // E_c per counted index (filters, and the selections not on its column), and E_all.
        let e_counts: Vec<Set> = r
            .counts
            .iter()
            .map(|i| sets.e(Some(plan.column(*i))))
            .collect();
        let e_all = sets.e(None);
        // Clean counts: `|bitmaps_c[v] ∩ (E_c − X)|` per value, `|E_all − X|`.
        let mut columns: Vec<BTreeMap<Value, usize>> = Vec::with_capacity(r.counts.len());
        for (i, e) in r.counts.iter().zip(&e_counts) {
            let clean = e.as_ref().map(|e| e.and_not(&x));
            let mut counts = BTreeMap::new();
            for (v, bits) in roots[i].position(0).bitmaps.iter() {
                let n = match &clean {
                    Some(c) => c.and_len(bits),
                    None => bits.len() - x.and_len(bits),
                };
                if n > 0 {
                    counts.insert(v.clone(), usize::try_from(n).expect("fits"));
                }
            }
            columns.push(counts);
        }
        let mut matched = match &e_all {
            Some(e) => e.and_not(&x).len(),
            // No condition: every clean row has exactly one bit in any involved index.
            None => {
                let root = roots.values().next().expect("at least one index");
                root.position(0)
                    .bitmaps
                    .iter()
                    .map(|(_, bits)| bits.len() - x.and_len(bits))
                    .sum()
            }
        };
        // R − W = (X − W) ∩ (⋃_c E_c ∪ E_all), read once with every involved column.
        let x_committed = x.and_not(&w);
        let reach: Set = e_counts
            .iter()
            .chain(std::iter::once(&e_all))
            .try_fold(Candidates::new(), |acc, e| e.as_ref().map(|e| acc.or(e)));
        let recheck = match reach {
            Some(reach) => x_committed.and(&reach),
            None => x_committed,
        };
        let ids: Vec<RowId> = recheck.iter().map(RowId::new).collect();
        let table = self.table_def_unguarded(r.table)?;
        let fetched = if recheck.is_empty() {
            None
        } else {
            let authority = self.reader_of(r.table);
            Some(
                authority
                    .multi_get(
                        self.snapshot.read_ts,
                        &ids,
                        Projection::Columns {
                            def: &table,
                            columns: &plan.columns,
                        },
                    )?
                    .into_batch()
                    .expect("a projected read"),
            )
        };
        // Each rechecked or own row, evaluated against every filter and selection: `get(c)`
        // is its value in column `c`.
        let at = |c: ColumnId| plan.columns.binary_search(&c).expect("an involved column");
        let filters: Vec<(ColumnId, &[Value])> = r
            .filters
            .iter()
            .map(|s| (plan.column(s.index), s.values.as_slice()))
            .collect();
        let selected: Vec<(ColumnId, &[Value])> = r
            .selections
            .iter()
            .map(|s| (plan.column(s.index), s.values.as_slice()))
            .collect();
        let counted: Vec<ColumnId> = r.counts.iter().map(|i| plan.column(*i)).collect();
        let mut matched_extra = 0_u64;
        let mut evaluate = |get: &dyn Fn(ColumnId) -> Value| {
            let meets = |(c, values): &(ColumnId, &[Value])| values.contains(&get(*c));
            if !filters.iter().all(meets) {
                return;
            }
            let failed: Vec<ColumnId> = selected
                .iter()
                .filter(|s| !meets(s))
                .map(|(c, _)| *c)
                .collect();
            if failed.is_empty() {
                matched_extra += 1;
            }
            for (k, c) in counted.iter().enumerate() {
                // Counted unless a selection on another column fails.
                if failed.iter().all(|f| f == c) {
                    *columns[k].entry(get(*c)).or_default() += 1;
                }
            }
        };
        if let Some(batch) = &fetched {
            for j in 0..batch.row_ids.len() {
                evaluate(&|c| batch.columns[at(c)].get(j));
            }
        }
        for (_, op) in &own {
            if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) = op {
                // slot: own rows have the snapshot's slot count
                evaluate(&|c| row.values()[c.index()].clone());
            }
        }
        matched += matched_extra;
        self.count_index_scan(0, ids.len(), 0);
        Ok(FacetCounts {
            matched: usize::try_from(matched).expect("fits"),
            columns: columns
                .into_iter()
                .map(|m| m.into_iter().filter(|(_, n)| *n > 0).collect())
                .collect(),
            rows_fetched: ids.len(),
        })
    }
}

/// The sets of a validated request (spec "Filtered counts" steps 1–3), shared by the counts,
/// the candidates and their estimates.
struct Sets<'p> {
    plan: &'p Plan,
    roots: BTreeMap<IndexId, LiveRoot<IndexRoot>>,
    /// `F`, `None`: every row.
    f: Set,
    /// Per selection, its column and set.
    selections: Vec<(ColumnId, Candidates)>,
}

impl Sets<'_> {
    /// `E` for a counted column `skip` (`None`: `E_all`).
    fn e(&self, skip: Option<ColumnId>) -> Set {
        self.selections
            .iter()
            .filter(|(c, _)| Some(*c) != skip)
            .fold(self.f.clone(), |e, (_, s)| and_set(e, s))
    }

    /// `⋃_c E_c ∪ E_all` for `r`'s counted indexes; `None`: every row (some `E` has no
    /// condition).
    fn reach(&self, r: &FacetRequest) -> Set {
        r.counts
            .iter()
            .map(|i| Some(self.plan.column(*i)))
            .chain(std::iter::once(None))
            .try_fold(Candidates::new(), |acc, skip| {
                self.e(skip).map(|e| acc.or(&e))
            })
    }
}

impl Txn<'_> {
    /// Captures every involved root of `plan` (`wait`: the forced reads' re-attach wait) and
    /// builds `F` and the selections' sets.
    fn facet_sets<'p>(&self, plan: &'p Plan, r: &FacetRequest, wait: bool) -> Result<Sets<'p>> {
        let mut roots = BTreeMap::new();
        let hook = self.engine.config.test.facet_capture.as_ref();
        for (i, def) in &plan.indexes {
            if let Some(hook) = hook {
                hook.run(*i, crate::testing::FacetCapture::Before);
            }
            roots.insert(*i, self.index_capture(def, wait)?);
            self.engine
                .index_stats
                .facet_root_captures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(hook) = hook {
                hook.run(*i, crate::testing::FacetCapture::After);
            }
        }
        let cond = |s: &FacetSelect| {
            let root: &LiveRoot<IndexRoot> = &roots[&s.index];
            Candidates::or_of(
                s.values
                    .iter()
                    .filter_map(|v| root.position(0).bitmaps.get(v)),
            )
        };
        let mut f: Set = None;
        for s in &r.filters {
            f = and_set(f, &cond(s));
        }
        let selections = r
            .selections
            .iter()
            .map(|s| (plan.column(s.index), cond(s)))
            .collect();
        Ok(Sets {
            plan,
            roots,
            f,
            selections,
        })
    }

    /// The write set's rows of `t`, ascending, with their operations.
    fn own_of(&self, t: TableId) -> Vec<(RowId, &WriteOp)> {
        self.writes
            .range((t, RowId::new(0))..)
            .take_while(|((table, _), _)| *table == t)
            .map(|((_, id), op)| (*id, op))
            .collect()
    }

    /// Phase 24 (ADR 0032 decision 4): the rows whose values meet every condition of `s`, as a
    /// batch of `columns` (table columns, in this order), `RowId` order, at the snapshot with
    /// this transaction's writes overlaid (Invariant 1: the rows a filtered scan returns).
    /// Rows of `C − ⋃D − W` are exact; those of `(C ∩ ⋃D) − W` are rechecked with one
    /// `multi_get` of the condition columns; the write set's rows are taken from their own
    /// images. The values come from a covering projection, else the row store (as
    /// [`Txn::index_scan`]).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`Txn::facet_counts_filtered`] for the conditions (an empty `conds` names no index);
    /// `NotCovered` after `reattach_wait`.
    pub fn bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.guarded(Some(s.table), || {
            self.bitmap_scan_unguarded(s, columns, true)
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
            self.bitmap_scan_unguarded(s, columns, false)
        })
    }

    fn bitmap_scan_unguarded(
        &self,
        s: &BitmapScan,
        columns: &[ColumnId],
        wait: bool,
    ) -> Result<Batch> {
        let r = s.as_request();
        let plan = self.facet_plan(&r)?;
        let sets = self.facet_sets(&plan, &r, wait)?;
        let c = sets.f.clone().expect("a bitmap scan has a condition");
        let own = self.own_of(s.table);
        let mut w = Candidates::new();
        for (id, _) in &own {
            w.insert(id.sequence);
        }
        let d = sets.roots.values().fold(Candidates::new(), |d, root| {
            d.or(&Candidates::or_of([&root.position(0).dirty]))
        });
        let committed = c.and_not(&w);
        let dirty = committed.and(&d);
        let table = self.table_def_unguarded(s.table)?;
        let conds: Vec<(ColumnId, &[Value])> = s
            .conds
            .iter()
            .map(|c| (plan.column(c.index), c.values.as_slice()))
            .collect();
        let meets = |get: &dyn Fn(ColumnId) -> Value| {
            conds.iter().all(|(c, values)| values.contains(&get(*c)))
        };
        // The dirty candidates rechecked with one `multi_get` of the condition columns.
        let mut exact = committed.and_not(&d);
        let (rechecked, mut passed) = (dirty.len(), 0_u64);
        if !dirty.is_empty() {
            let ids: Vec<RowId> = dirty.iter().map(RowId::new).collect();
            let batch = self
                .reader_of(s.table)
                .multi_get(
                    self.snapshot.read_ts,
                    &ids,
                    Projection::Columns {
                        def: &table,
                        columns: &plan.columns,
                    },
                )?
                .into_batch()
                .expect("a projected read");
            let at = |c: ColumnId| plan.columns.binary_search(&c).expect("a condition column");
            for (j, id) in batch.row_ids.iter().enumerate() {
                if meets(&|c| batch.columns[at(c)].get(j)) {
                    exact.insert(id.sequence);
                    passed += 1;
                }
            }
        }
        let ids: Vec<RowId> = exact.iter().map(RowId::new).collect();
        // The columns: a projection covering the snapshot and every column, else the store.
        let projections: Vec<ProjectionDef> = self
            .projections_of(s.table)
            .into_iter()
            .filter(|p| columns.iter().all(|c| p.columns.contains(c)))
            .collect();
        let covering = projections.iter().any(|p| self.projection_covers(p.id));
        let authority = self.reader_of(s.table);
        let fetched = if covering && !columns.is_empty() {
            match self.fetch_from_projections(&projections, &ids, columns) {
                Some(batch) => batch,
                None => self.fetch_from_store(&*authority, &table, &ids, columns)?,
            }
        } else {
            self.fetch_from_store(&*authority, &table, &ids, columns)?
        };
        let own: Vec<(RowId, &Row)> = own
            .into_iter()
            .filter_map(|(id, op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)
                    // slot: own rows have the snapshot's slot count
                    if meets(&|c| row.values()[c.index()].clone()) =>
                {
                    Some((id, row))
                }
                _ => None,
            })
            .collect();
        self.count_index_scan(
            usize::try_from(committed.len()).unwrap_or(usize::MAX),
            usize::try_from(rechecked).unwrap_or(usize::MAX),
            usize::try_from(rechecked - passed).unwrap_or(usize::MAX),
        );
        Ok(merge_batch(fetched, &own, &table, columns))
    }

    /// The captured roots of `plan` without waiting, each counted in
    /// `IndexStats::estimate_captures`; `None` if one does not cover the snapshot now.
    fn estimate_roots(&self, plan: &Plan) -> Option<BTreeMap<IndexId, LiveRoot<IndexRoot>>> {
        let mut roots = BTreeMap::new();
        for (i, def) in &plan.indexes {
            let root = self.index_capture(def, false).ok()?;
            self.engine
                .index_stats
                .estimate_captures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            roots.insert(*i, root);
        }
        Some(roots)
    }

    /// Phase 24 (spec "Bitmap scan"): the upper bound of [`Txn::bitmap_scan`]'s rows, the
    /// smallest condition's cardinality (the sum of its values' bitmaps) in the captured roots
    /// plus the write set's rows of the table, with the table's rows bound (item 8b, the
    /// selectivity rule's denominator); `None` if an index does not cover the snapshot now (no
    /// wait) or the scan is invalid. O(conditions × values).
    pub fn bitmap_estimate(&self, s: &BitmapScan) -> Option<Estimate> {
        let plan = self.facet_plan(&s.as_request());
        // Review of items 6a–6c, L3: the planner asks only valid scans.
        debug_assert!(
            plan.is_ok(),
            "bitmap_estimate of an invalid scan: {:?}",
            plan.as_ref().err()
        );
        let plan = plan.ok()?;
        let roots = self.estimate_roots(&plan)?;
        let smallest = s.conds.iter().map(|c| cardinality(&roots, c)).min()?;
        let own = self.own_of(s.table).len() as u64;
        Some(Estimate {
            candidates: smallest + own,
            rows: rows_bound(&roots) + own,
        })
    }

    /// Phase 24 (spec review round 2, M1): the `Fetch` facet path's candidates, the visible
    /// rows of `⋃_c E_c ∪ E_all` (every row once, a superset of the rows any count or
    /// `matched` of `r` can take), as a batch of `columns`, `RowId` order: the committed
    /// versions of the write set's rows are left out and every own image (insert, update,
    /// patch) is added. No recheck: the caller evaluates every filter, selection and residual
    /// on the fetched columns, so `columns` must hold the condition columns. With no condition
    /// in some `E`, every visible row.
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
    /// automatic `Fetch` path of `nexdb_query::facets`, which then falls back to a scan; review
    /// of items 6a–6c, M1).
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
            let plan = self.facet_plan(r)?;
            // Review of items 6a–6c, L2: the caller evaluates the conditions on the fetched
            // columns, so they must be among them.
            debug_assert!(
                r.filters
                    .iter()
                    .chain(&r.selections)
                    .all(|s| columns.contains(&plan.column(s.index))),
                "facet_candidates without a condition column: {columns:?}"
            );
            let sets = self.facet_sets(&plan, r, wait)?;
            let reach = match sets.reach(r) {
                Some(reach) => reach,
                // Every visible row has the bit of its value in every index (ADR 0008).
                None => {
                    let root = sets.roots.values().next().expect("at least one index");
                    Candidates::or_of(root.position(0).bitmaps.iter().map(|(_, b)| b))
                }
            };
            let own = self.own_of(r.table);
            let mut w = Candidates::new();
            for (id, _) in &own {
                w.insert(id.sequence);
            }
            let ids: Vec<RowId> = reach.and_not(&w).iter().map(RowId::new).collect();
            let table = self.table_def_unguarded(r.table)?;
            // Bits are a superset: a candidate not visible at `read_ts` is skipped.
            let committed = self
                .reader_of(r.table)
                .multi_get(
                    self.snapshot.read_ts,
                    &ids,
                    Projection::Columns {
                        def: &table,
                        columns,
                    },
                )?
                .into_batch()
                .expect("a projected read");
            let own: Vec<(RowId, &Row)> = own
                .into_iter()
                .filter_map(|(id, op)| match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                        Some((id, row))
                    }
                    WriteOp::Delete(..) => None,
                })
                .collect();
            self.count_index_scan(ids.len(), 0, 0);
            Ok(merge_batch(committed, &own, &table, columns))
        }
    }

    /// Phase 24: the bound of [`Txn::facet_candidates`]' rows, `min(rows, Σ over the distinct
    /// E_c and E_all of their smallest condition's cardinality) + |W|` (an `E` without a
    /// condition counts every row; item 9: an `E_c` whose column has no selection equals
    /// `E_all` and is counted once, spec deviation, note 11); `None` if an index does not cover the snapshot now (no wait) or the
    /// request is invalid. `rows` is the smallest total of an involved index's bitmaps: every
    /// row visible at the snapshot has a bit in every index (ADR 0008), so it bounds the rows
    /// at any covered snapshot, where a root's row count (the rows that exist now) would
    /// undercount an older snapshot of a table that shrank since (spec deviation, note 7).
    ///
    /// Review of items 6a–6c, M2: the bound holds against the roots this call captures. A
    /// later read captures its own roots, whose bits can include a row that took a selected
    /// value after this capture (its bit is in the later root only), so the later read's
    /// candidates can exceed this estimate. It is a plan-time figure for the selectivity
    /// rule, never a hard cap or a buffer size.
    pub fn facet_candidates_estimate(&self, r: &FacetRequest) -> Option<Estimate> {
        let plan = self.facet_plan(r);
        // Review of items 6a–6c, L3: the planner asks only valid requests.
        debug_assert!(
            plan.is_ok(),
            "facet_candidates_estimate of an invalid request: {:?}",
            plan.as_ref().err()
        );
        let plan = plan.ok()?;
        let roots = self.estimate_roots(&plan)?;
        let rows = rows_bound(&roots);
        // Per E, its conditions: every filter, and the selections not on the skipped column.
        let bound = |skip: Option<ColumnId>| {
            r.filters
                .iter()
                .chain(
                    r.selections
                        .iter()
                        .filter(|s| Some(plan.column(s.index)) != skip),
                )
                .map(|c| cardinality(&roots, c))
                .min()
                .unwrap_or(rows)
        };
        // Item 9: an `E_c` whose column has no selection is `E_all` (the same conditions), so
        // only the counted columns with a selection of their own add a term.
        let selected: BTreeSet<ColumnId> =
            r.selections.iter().map(|s| plan.column(s.index)).collect();
        let sum: u64 = r
            .counts
            .iter()
            .map(|i| plan.column(*i))
            .filter(|c| selected.contains(c))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(Some)
            .chain(std::iter::once(None))
            .map(bound)
            .sum();
        let own = self.own_of(r.table).len() as u64;
        Some(Estimate {
            candidates: sum.min(rows) + own,
            rows: rows + own,
        })
    }
}

/// The rows of the captured roots' table at any covered snapshot, committed: the smallest total
/// of a root's bitmap lengths (every visible row has a bit in every index, ADR 0008).
fn rows_bound(roots: &BTreeMap<IndexId, LiveRoot<IndexRoot>>) -> u64 {
    roots
        .values()
        .map(|root| {
            root.position(0)
                .bitmaps
                .iter()
                .map(|(_, b)| b.len())
                .sum::<u64>()
        })
        .min()
        .unwrap_or(0)
}

/// A condition's cardinality in the captured roots: the sum of its values' bitmaps.
fn cardinality(roots: &BTreeMap<IndexId, LiveRoot<IndexRoot>>, c: &FacetSelect) -> u64 {
    let root = &roots[&c.index];
    c.values
        .iter()
        .filter_map(|v| root.position(0).bitmaps.get(v))
        .map(crate::pbitmap::PBitmap::len)
        .sum()
}
