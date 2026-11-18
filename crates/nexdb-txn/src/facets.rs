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

use nexdb_core::{ColumnId, Error, IndexDef, IndexId, Result, RowId, TableId, Value};

use crate::index::IndexRoot;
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
        // commit needed).
        let mut roots: BTreeMap<IndexId, LiveRoot<IndexRoot>> = BTreeMap::new();
        for (i, def) in &plan.indexes {
            roots.insert(*i, self.index_capture(def, wait)?);
        }
        let cond = |s: &FacetSelect| {
            let root = &roots[&s.index];
            Candidates::or_of(s.values.iter().filter_map(|v| root.bitmaps.get(v)))
        };
        // F, and each selection's set with its column.
        let mut f: Set = None;
        for s in &r.filters {
            f = and_set(f, &cond(s));
        }
        let selections: Vec<(ColumnId, Candidates)> = r
            .selections
            .iter()
            .map(|s| (plan.column(s.index), cond(s)))
            .collect();
        // W, and X = W ∪ ⋃ D over every involved index.
        let own: Vec<(RowId, &WriteOp)> = self
            .writes
            .range((r.table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == r.table)
            .map(|((_, id), op)| (*id, op))
            .collect();
        let mut w = Candidates::new();
        for (id, _) in &own {
            w.insert(id.sequence);
        }
        let x = roots
            .values()
            .fold(w.clone(), |x, root| x.or(&Candidates::or_of([&root.dirty])));
        // E_c per counted index (filters, and the selections not on its column), and E_all.
        let e_of = |skip: Option<ColumnId>| {
            selections
                .iter()
                .filter(|(c, _)| Some(*c) != skip)
                .fold(f.clone(), |e, (_, s)| and_set(e, s))
        };
        let e_counts: Vec<Set> = r
            .counts
            .iter()
            .map(|i| e_of(Some(plan.column(*i))))
            .collect();
        let e_all = e_of(None);
        // Clean counts: `|bitmaps_c[v] ∩ (E_c − X)|` per value, `|E_all − X|`.
        let mut columns: Vec<BTreeMap<Value, usize>> = Vec::with_capacity(r.counts.len());
        for (i, e) in r.counts.iter().zip(&e_counts) {
            let clean = e.as_ref().map(|e| e.and_not(&x));
            let mut counts = BTreeMap::new();
            for (v, bits) in roots[i].bitmaps.iter() {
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
                root.bitmaps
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
