//! Filtered facet counts and bitmap scans over a table's bitmap indexes (ADR-0032, ADR-0033):
//! the request types, the validated plan, the sets over the captured roots and the algebra of
//! the counts, the bitmap scan, the candidates and their estimates (built without the
//! transaction). The engine's transaction keeps the read guard, the catalog lookups, the root
//! capture, the write-set walk, the fetch from the store and the merge.

use rizzdb_core::ctx::Resources;
use std::collections::{BTreeMap, BTreeSet};

use rizzdb_core::{
    Bands, BitmapColumn, ColumnId, Error, IndexDef, IndexId, Result, Row, RowId, TableDef, TableId,
    Timestamp, Value,
};

use crate::pbitmap::{Candidates, PBitmap};
use crate::rep::LiveRoot;
use crate::root::{IndexRoot, PositionRoot};
use crate::source::RowSource;

/// One position of a bitmap index (ADR-0033: position `p` is the index's `p`-th column,
/// `IndexDef::bitmap_positions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IndexColumn {
    /// A bitmap index.
    pub index: IndexId,
    /// Its position.
    pub position: u8,
}

impl IndexColumn {
    /// Position `position` of `index`.
    pub fn new(index: IndexId, position: u8) -> Self {
        Self { index, position }
    }
}

/// The first position of `index` (the only one of a single-column index).
impl From<IndexId> for IndexColumn {
    fn from(index: IndexId) -> Self {
        Self::new(index, 0)
    }
}

/// One position's condition: rows whose value at the position (its band, a `Value::Int64`
/// band number, at a banded position) is any of `values` (OR). An empty `values` selects
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FacetSelect {
    /// A bitmap index of the request's table.
    pub index: IndexId,
    /// The index's position.
    pub position: u8,
    /// The values or band numbers (OR).
    pub values: Vec<Value>,
}

impl FacetSelect {
    /// The condition `values` on position `position` of `index`.
    pub fn new(index: IndexId, position: u8, values: Vec<Value>) -> Self {
        Self {
            index,
            position,
            values,
        }
    }

    /// The addressed position.
    pub fn at(&self) -> IndexColumn {
        IndexColumn::new(self.index, self.position)
    }
}

/// A filtered, disjunctive facet request on one table (ADR-0032 decision 1).
#[derive(Clone, Debug, PartialEq)]
pub struct FacetRequest {
    /// The table.
    pub table: TableId,
    /// A set of row sequences every count and `matched` is restricted to (a full-text match);
    /// `None`: no restriction. Applied like a filter; a row outside the table's visible rows
    /// at the snapshot is never counted.
    pub rows: Option<Candidates>,
    /// A set of row sequences every count and `matched` leaves out (the rows outside a range an
    /// ordered index answers, when they are fewer than the rows inside); `None`: none left out.
    /// Applied like a filter, after `rows`.
    pub rows_not: Option<Candidates>,
    /// Conditions applied to every counted column, its own included, and to `matched`.
    pub filters: Vec<FacetSelect>,
    /// Conditions ANDed across columns, at most one per position; a counted column's counts
    /// leave out the selection on its own column (disjunctive), `matched` takes all.
    pub selections: Vec<FacetSelect>,
    /// The positions whose values (bands, at a banded position) are counted.
    pub counts: Vec<IndexColumn>,
}

/// The answer to a [`FacetRequest`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FacetCounts {
    /// Rows under every filter and selection.
    pub matched: usize,
    /// Per counted position, in request order: `(value, rows)` in value order, no zeros; at a
    /// banded position `(Value::Int64(band), rows)` in band order.
    pub columns: Vec<Vec<(Value, usize)>>,
    /// Per counted JSON path, in query order (`ADR-0049`): `(value, rows)` in value order, no
    /// zeros.
    pub json_columns: Vec<Vec<(Value, usize)>>,
    /// Per counted position, in request order, its bands (`None`: unbanded), so a band number
    /// maps to its bounds.
    pub bands: Vec<Option<Bands>>,
    /// Committed rows read for rechecks, `|R − W|`: never a clean row, never a row of the write
    /// set.
    pub rows_fetched: usize,
}

/// A conjunction of bitmap conditions on one table (ADR-0032 decision 4): rows whose value
/// meets every condition (each an OR of values, or band numbers, at one index position).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapScan {
    /// The table.
    pub table: TableId,
    /// At least one condition, ANDed.
    pub conds: Vec<FacetSelect>,
}

impl BitmapScan {
    /// The conditions as a facet request's filters (the same validation). Hidden: the
    /// engine's scan and estimate call it; `rizzdb_txn::BitmapScan` carries it to the crates
    /// above, which may not call it (ADR-0041 decision 7, `cargo xtask check-disallowed`).
    #[doc(hidden)]
    pub fn as_request(&self) -> FacetRequest {
        FacetRequest {
            rows: None,
            rows_not: None,
            table: self.table,
            filters: self.conds.clone(),
            selections: Vec::new(),
            counts: Vec::new(),
        }
    }
}

/// A plan-time estimate from the roots one call captures: the read's candidates and the
/// table's rows, both upper bounds at the snapshot (never a cap on a later read, which captures
/// its own roots).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    /// The read's candidates (rows it can return or fetch), own writes included.
    pub candidates: u64,
    /// The table's rows: the smallest total of a captured position's bitmap lengths (every
    /// row visible at a covered snapshot has a bit at every position of every index, ADR
    /// 0008) plus the write set's rows of the table.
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

/// A validated request: per involved index its definition, per involved position its column
/// and bands (built without the transaction).
pub struct FacetPlan {
    /// Every involved index (filters, selections, counts), once: one capture each.
    indexes: BTreeMap<IndexId, IndexDef>,
    /// Every involved position, once.
    pub(crate) positions: BTreeMap<IndexColumn, BitmapColumn>,
    /// The involved columns, ascending (the recheck's projection).
    pub(crate) columns: Vec<ColumnId>,
}

impl FacetPlan {
    /// Validation checks: every index is a bitmap index of the request's table at the snapshot
    /// with the addressed position, every value admitted by its column's type (a band number of
    /// `0..=len` at a banded position), at most one selection per position, at most one position
    /// per column, and at least one index.
    ///
    /// `table` is the request's table at the snapshot; `index_def` looks an index up in the
    /// same catalog (its errors are returned as they are).
    ///
    /// # Errors
    ///
    /// As `Txn::facet_counts_filtered`'s validation, and `index_def`'s.
    pub fn new(
        table: &TableDef,
        r: &FacetRequest,
        index_def: &dyn Fn(IndexId) -> Result<IndexDef>,
    ) -> Result<Self> {
        let mut indexes: BTreeMap<IndexId, IndexDef> = BTreeMap::new();
        let mut positions: BTreeMap<IndexColumn, BitmapColumn> = BTreeMap::new();
        let mut by_column: BTreeMap<ColumnId, IndexColumn> = BTreeMap::new();
        let all = r
            .filters
            .iter()
            .chain(&r.selections)
            .map(|s| (s.at(), Some(&s.values)))
            .chain(r.counts.iter().map(|c| (*c, None)));
        for (at, values) in all {
            let i = at.index;
            let def = index_def(i)?;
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
            let Some(position) = def
                .bitmap_positions()
                .get(usize::from(at.position))
                .cloned()
            else {
                return Err(invalid(format!(
                    "index {:?} has no position {} ({} positions)",
                    def.name,
                    at.position,
                    def.bitmap_positions().len()
                )));
            };
            let column = position.column;
            if let Some(values) = values {
                let data_type = table.columns[column.index()].data_type;
                let bad = match &position.bands {
                    // A band number of `0..=len`.
                    Some(b) => values.iter().find(|v| {
                        !matches!(v, Value::Int64(n)
                            if usize::try_from(*n).is_ok_and(|n| n <= b.len()))
                    }),
                    None => values.iter().find(|v| !data_type.admits(v)),
                };
                if let Some(v) = bad {
                    return Err(invalid(match &position.bands {
                        Some(b) => format!(
                            "{v:?} is not a band of column {:?} (index {:?} position {}, bands 0..={})",
                            table.columns[column.index()].name,
                            def.name,
                            at.position,
                            b.len()
                        ),
                        None => format!(
                            "{v:?} is not a value of column {:?} (index {:?})",
                            table.columns[column.index()].name,
                            def.name
                        ),
                    }));
                }
            }
            match by_column.insert(column, at) {
                Some(other) if other != at => {
                    return Err(invalid(format!(
                        "two indexes on column {:?} in one facet request",
                        table.columns[column.index()].name
                    )));
                }
                _ => {}
            }
            positions.insert(at, position);
            indexes.insert(i, def);
        }
        let mut selected = BTreeSet::new();
        if let Some(s) = r.selections.iter().find(|s| !selected.insert(s.at())) {
            return Err(invalid(format!(
                "two selections on index {:?} position {}",
                indexes[&s.index].name, s.position
            )));
        }
        if indexes.is_empty() {
            return Err(invalid("a facet request names no index".to_owned()));
        }
        Ok(Self {
            indexes,
            positions,
            columns: by_column.into_keys().collect(),
        })
    }

    /// Every involved index with its definition, once (one capture each; the transaction's
    /// root capture walks them).
    pub fn indexes(&self) -> &BTreeMap<IndexId, IndexDef> {
        &self.indexes
    }

    pub(crate) fn column(&self, c: IndexColumn) -> ColumnId {
        self.positions[&c].column
    }

    /// A row's code at `c` from its value `v` of `c`'s column: the value, or its band.
    pub(crate) fn code(&self, c: IndexColumn, v: &Value) -> Value {
        self.positions[&c].code_of(v)
    }

    /// Debug-build check: the caller of `Txn::facet_candidates` evaluates the conditions on the
    /// fetched `columns`, so they must be among them.
    pub fn debug_assert_fetches_conditions(&self, r: &FacetRequest, columns: &[ColumnId]) {
        debug_assert!(
            r.filters
                .iter()
                .chain(&r.selections)
                .all(|s| columns.contains(&self.column(s.at()))),
            "facet_candidates without a condition column: {columns:?}"
        );
    }

    /// The planner asks only valid requests (`what` names the estimate; a debug assertion);
    /// `None` for an invalid one.
    pub fn of_estimate(plan: Result<Self>, what: &str) -> Option<Self> {
        debug_assert!(plan.is_ok(), "{what}: {:?}", plan.as_ref().err());
        plan.ok()
    }
}

/// The sets of a validated request, shared by the counts, the candidates and their estimates.
pub struct FacetSets<'p> {
    plan: &'p FacetPlan,
    /// One root per involved index (one capture for all its positions).
    roots: FacetRoots,
    /// `F`, `None`: every row.
    f: Set,
    /// Per selection, its column and set.
    selections: Vec<(ColumnId, Candidates)>,
}

impl<'p> FacetSets<'p> {
    /// Consumes the precomputed sets and returns the conservative filter candidate superset
    /// (`F`), or `None` when no filter conjunct constrained the request.
    pub fn into_filter_candidates(self) -> Option<Candidates> {
        self.f
    }

    /// Consumes the precomputed sets and returns `(candidates, dirty)`: `candidates` is the
    /// conservative filter superset (`F`) and `dirty` is `⋃ D` across every involved position.
    /// Every committed row in `candidates \ dirty` is guaranteed to satisfy every filter
    /// condition at the snapshot without reading the row store (`ADR-0008`).
    pub fn into_filter_candidates_and_dirty(self) -> Option<(Candidates, Candidates)> {
        let dirty = self.dirty(Candidates::new());
        self.f.map(|f| (f, dirty))
    }

    /// `F` and the selections' sets of `plan`'s request `r` from `roots`, one captured root per
    /// involved index (the transaction captures, the sets are built here).
    pub fn new(plan: &'p FacetPlan, r: &FacetRequest, roots: FacetRoots) -> Self {
        let cond = |s: &FacetSelect| {
            let root: &LiveRoot<IndexRoot> = &roots[&s.index];
            let position = root.position(usize::from(s.position));
            Candidates::or_of(s.values.iter().filter_map(|v| position.bitmaps.get(v)))
        };
        // Row restriction, within the rows the snapshot can count: one involved position's
        // bitmaps (every clean visible row has a bit there, ADR-0008) and every involved
        // position's dirty rows (rechecked by value, so a row the snapshot does not see is not
        // counted). `rows_not` is taken out of the same visible rows.
        let mut f: Set = (r.rows.is_some() || r.rows_not.is_some()).then(|| {
            let at = |c: &IndexColumn| {
                let root: &LiveRoot<IndexRoot> = &roots[&c.index];
                root.position(usize::from(c.position))
            };
            let first = plan.positions.keys().next().expect("at least one position");
            let mut visible = Candidates::or_of(at(first).bitmaps.iter().map(|(_, b)| b));
            for c in plan.positions.keys() {
                visible = visible.or(&Candidates::or_of([&at(c).dirty]));
            }
            let visible = match &r.rows {
                Some(rows) => rows.and(&visible),
                None => visible,
            };
            match &r.rows_not {
                Some(not) => visible.and_not(not),
                None => visible,
            }
        });
        for s in &r.filters {
            f = and_set(f, &cond(s));
        }
        let selections = r
            .selections
            .iter()
            .map(|s| (plan.column(s.at()), cond(s)))
            .collect();
        Self {
            plan,
            roots,
            f,
            selections,
        }
    }

    /// The captured state of position `c`.
    fn position(&self, c: IndexColumn) -> &PositionRoot {
        self.roots[&c.index].position(usize::from(c.position))
    }

    /// `base ∪ ⋃ D` over every involved position.
    fn dirty(&self, base: Candidates) -> Candidates {
        self.plan.positions.keys().fold(base, |x, c| {
            x.or(&Candidates::or_of([&self.position(*c).dirty]))
        })
    }

    /// Which `E` a counted column has: `Some(c)` if a selection is on its column `c`, else
    /// `None` (its `E` is `E_all`).
    fn e_key(&self, column: ColumnId) -> Option<ColumnId> {
        self.selections
            .iter()
            .any(|(c, _)| *c == column)
            .then_some(column)
    }

    /// `E` for a counted column `skip` (`None`: `E_all`).
    fn e(&self, skip: Option<ColumnId>) -> Set {
        self.selections
            .iter()
            .filter(|(c, _)| Some(*c) != skip)
            .fold(self.f.clone(), |e, (_, s)| and_set(e, s))
    }

    /// `⋃_c E_c ∪ E_all` for `r`'s counted positions; `None`: every row (some `E` has no
    /// condition).
    fn reach(&self, r: &FacetRequest) -> Set {
        r.counts
            .iter()
            .map(|c| Some(self.plan.column(*c)))
            .chain(std::iter::once(None))
            .try_fold(Candidates::new(), |acc, skip| {
                self.e(skip).map(|e| acc.or(&e))
            })
    }
}

/// The captured roots of a request, one per involved index (one capture for all its
/// positions).
pub type FacetRoots = BTreeMap<IndexId, LiveRoot<IndexRoot>>;

/// A row of the transaction's write set, as the algebra sees it: its id and its image (`None`:
/// deleted).
#[derive(Clone, Copy, Debug)]
pub struct OwnRow<'a> {
    /// The row.
    pub id: RowId,
    /// Its image in the write set (insert, update, patch); `None` for a delete.
    pub row: Option<&'a Row>,
}

/// `W`: the write set's rows.
fn own_set(own: &[OwnRow<'_>]) -> Candidates {
    let mut w = Candidates::new();
    for own in own {
        w.insert(own.id.sequence);
    }
    w
}

/// The write set's images (inserts, updates, patches), ascending: what a merge adds.
pub fn images<'a>(own: &[OwnRow<'a>]) -> Vec<(RowId, &'a Row)> {
    own.iter()
        .filter_map(|own| own.row.map(|row| (own.id, row)))
        .collect()
}

/// The facet counts of `r` (the algebra of `Txn::facet_counts_filtered`) from its plan, its
/// sets over the captured roots, the write set's rows of the table at the snapshot (`own`,
/// ascending) and the table's committed rows at `read_ts`. `rows` yields the table's reader;
/// it is called only when some committed row needs a recheck, once.
///
/// # Errors
///
/// `rows`' and the recheck read's.
#[allow(clippy::too_many_arguments)]
pub fn facet_counts<R: RowSource + ?Sized>(
    plan: &FacetPlan,
    sets: &FacetSets<'_>,
    r: &FacetRequest,
    table: &TableDef,
    read_ts: Timestamp,
    own: &[OwnRow<'_>],
    rows: &dyn Fn() -> Result<std::sync::Arc<R>>,
    res: &dyn Resources,
) -> Result<FacetCounts> {
    // W, and X = W ∪ ⋃ D over every involved position (excluding the other positions of an
    // involved index).
    let w = own_set(own);
    let x = sets.dirty(w.clone());
    // E_c per counted position (filters, and the selections not on its column), and E_all:
    // built once per distinct set (a position without a selection on its column has E_all),
    // with `E_c − X` prepared once for every position that has it.
    let keys: Vec<Option<ColumnId>> = r
        .counts
        .iter()
        .map(|c| sets.e_key(plan.column(*c)))
        .collect();
    let mut e_by_key: BTreeMap<Option<ColumnId>, (Set, Option<crate::pbitmap::DenseCandidates>)> =
        BTreeMap::new();
    for key in keys.iter().copied().chain(std::iter::once(None)) {
        e_by_key.entry(key).or_insert_with(|| {
            let e = sets.e(key);
            let clean = e
                .as_ref()
                .map(|e| crate::pbitmap::DenseCandidates::new(&e.and_not(&x)));
            (e, clean)
        });
    }
    let e_all = &e_by_key[&None].0;
    // Clean counts: `|bitmaps_c[v] ∩ (E_c − X)|` per value, `|E_all − X|`.
    let mut columns: Vec<BTreeMap<Value, usize>> = Vec::with_capacity(r.counts.len());
    for (c, key) in r.counts.iter().zip(&keys) {
        let clean = &e_by_key[key].1;
        let mut counts = BTreeMap::new();
        for (v, bits) in sets.position(*c).bitmaps.iter() {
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
    let mut matched = match e_all {
        Some(e) => e.and_not(&x).len(),
        // No condition: every clean row has exactly one bit at any involved position.
        None => {
            let first = *plan.positions.keys().next().expect("at least one position");
            sets.position(first)
                .bitmaps
                .iter()
                .map(|(_, bits)| bits.len() - x.and_len(bits))
                .sum()
        }
    };
    // R − W = (X − W) ∩ (⋃_c E_c ∪ E_all), read once with every involved column.
    let x_committed = x.and_not(&w);
    let reach: Set = e_by_key
        .values()
        .try_fold(Candidates::new(), |acc, (e, _)| {
            e.as_ref().map(|e| acc.or(e))
        });
    let recheck = match reach {
        Some(reach) => x_committed.and(&reach),
        None => x_committed,
    };
    // Each rechecked or own row, evaluated against every filter and selection: `get(c)` is
    // its value in column `c`, compared by code (the band at a banded position).
    let at = |c: ColumnId| plan.columns.binary_search(&c).expect("an involved column");
    let filters: Vec<(IndexColumn, &[Value])> = r
        .filters
        .iter()
        .map(|s| (s.at(), s.values.as_slice()))
        .collect();
    let selected: Vec<(IndexColumn, &[Value])> = r
        .selections
        .iter()
        .map(|s| (s.at(), s.values.as_slice()))
        .collect();
    let mut matched_extra = 0_u64;
    let mut evaluate = |get: &dyn Fn(ColumnId) -> Value| {
        let code = |c: IndexColumn| plan.code(c, &get(plan.column(c)));
        let meets = |(c, values): &(IndexColumn, &[Value])| values.contains(&code(*c));
        if !filters.iter().all(meets) {
            return;
        }
        // One position per column (`FacetPlan::new`), so positions stand for columns here.
        let failed: Vec<IndexColumn> = selected
            .iter()
            .filter(|s| !meets(s))
            .map(|(c, _)| *c)
            .collect();
        if failed.is_empty() {
            matched_extra += 1;
        }
        for (k, c) in r.counts.iter().enumerate() {
            // Counted unless a selection on another column fails.
            if failed.iter().all(|f| f == c) {
                *columns[k].entry(code(*c)).or_default() += 1;
            }
        }
    };
    const RECHECK_CHUNK: usize = 4_096;
    let mut rows_fetched = 0usize;
    if !recheck.is_empty() {
        // The reader is obtained only for a recheck, as before.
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
                evaluate(&|c| batch.columns[at(c)].get(j));
            }
        }
    }
    for own in own {
        if let Some(row) = own.row
            && r.rows
                .as_ref()
                .is_none_or(|rows| rows.contains(own.id.sequence))
            && r.rows_not
                .as_ref()
                .is_none_or(|not| !not.contains(own.id.sequence))
        {
            // slot: own rows have the snapshot's slot count
            evaluate(&|c| row.values()[c.index()].clone());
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

/// The rows `r` matches (the rows [`facet_counts`]' `matched` counts), as a set, for a
/// transaction without writes on the table: `E_all − ⋃D` from the captured bitmaps, and the
/// rows of `E_all ∩ ⋃D` that meet every filter and selection at `read_ts` (read once with the
/// involved columns, as the counts' recheck). `None` without a condition (every row matches:
/// there is no set to build). The second value is the number of rows rechecked.
///
/// # Errors
///
/// `rows`' and the recheck read's.
pub fn facet_matched_rows<R: RowSource + ?Sized>(
    plan: &FacetPlan,
    sets: &FacetSets<'_>,
    r: &FacetRequest,
    table: &TableDef,
    read_ts: Timestamp,
    rows: &dyn Fn() -> Result<std::sync::Arc<R>>,
    res: &dyn Resources,
) -> Result<Option<(Candidates, usize)>> {
    let Some(e_all) = sets.e(None) else {
        return Ok(None);
    };
    let x = sets.dirty(Candidates::new());
    let mut matched = e_all.and_not(&x);
    let recheck = x.and(&e_all);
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
                s.values
                    .contains(&plan.code(c, &batch.columns[at(plan.column(c))].get(j)))
            };
            if r.filters.iter().chain(&r.selections).all(meets) {
                matched.insert(batch.row_ids[j].sequence);
            }
        }
    }
    Ok(Some((matched, rechecked)))
}

/// What `Txn::bitmap_scan` returns, before the fetch from the store.
pub struct ScanRows<'a> {
    /// The committed rows that meet every condition at the snapshot, outside the write set,
    /// ascending: the exact candidates and the rechecked dirty ones that passed.
    pub ids: Vec<RowId>,
    /// The write set's rows that meet every condition, ascending, with their images.
    pub own: Vec<(RowId, &'a Row)>,
    /// The committed candidates (outside the write set).
    pub committed: u64,
    /// The dirty candidates rechecked.
    pub rechecked: u64,
    /// The rechecked candidates that met every condition.
    pub passed: u64,
}

/// The rows of `s` (the algebra of `Txn::bitmap_scan`) from its plan, its sets over the
/// captured roots and the write set's rows of the table at the snapshot (`own`, ascending).
/// Rows of `C − ⋃D − W` are exact; those of `(C ∩ ⋃D) − W` are rechecked in bounded chunks of the
/// condition columns at `read_ts`; `rows` yields the table's reader and is called only when
/// there is a dirty candidate, once.
///
/// # Errors
///
/// `rows`' and the recheck read's.
#[allow(clippy::too_many_arguments)]
pub fn bitmap_scan<'a, R: RowSource + ?Sized>(
    plan: &FacetPlan,
    sets: &FacetSets<'_>,
    s: &BitmapScan,
    table: &TableDef,
    read_ts: Timestamp,
    own: &[OwnRow<'a>],
    rows: &dyn Fn() -> Result<std::sync::Arc<R>>,
    res: &dyn Resources,
) -> Result<ScanRows<'a>> {
    let c = sets.f.clone().expect("a bitmap scan has a condition");
    let w = own_set(own);
    let d = sets.dirty(Candidates::new());
    let committed = c.and_not(&w);
    let dirty = committed.and(&d);
    // Each condition compared by code (band) at its position.
    let meets = |get: &dyn Fn(ColumnId) -> Value| {
        s.conds.iter().all(|c| {
            c.values
                .contains(&plan.code(c.at(), &get(plan.column(c.at()))))
        })
    };
    // The dirty candidates rechecked in bounded chunks of the condition columns.
    let mut exact = committed.and_not(&d);
    let (rechecked, mut passed) = (dirty.len(), 0_u64);
    if !dirty.is_empty() {
        const RECHECK_CHUNK: usize = 4_096;
        // The reader is obtained only for a recheck, as before.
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
        }
    }
    let ids: Vec<RowId> = exact.iter().map(RowId::new).collect();
    let own: Vec<(RowId, &Row)> = own
        .iter()
        .filter_map(|own| match own.row {
            // slot: own rows have the snapshot's slot count
            Some(row) if meets(&|c| row.values()[c.index()].clone()) => Some((own.id, row)),
            _ => None,
        })
        .collect();
    Ok(ScanRows {
        ids,
        own,
        committed: committed.len(),
        rechecked,
        passed,
    })
}

/// The committed candidates of `r` (the algebra of `Txn::facet_candidates`), the rows of
/// `⋃_c E_c ∪ E_all` outside the write set (`own`), ascending; every row of the captured bitmaps
/// when some `E` has no condition.
pub fn facet_candidates(
    plan: &FacetPlan,
    sets: &FacetSets<'_>,
    r: &FacetRequest,
    own: &[OwnRow<'_>],
) -> Vec<RowId> {
    let reach = match sets.reach(r) {
        Some(reach) => reach,
        // Every visible row has the bit of its value at every position (ADR-0008).
        None => {
            let first = *plan.positions.keys().next().expect("at least one position");
            Candidates::or_of(sets.position(first).bitmaps.iter().map(|(_, b)| b))
        }
    };
    let w = own_set(own);
    reach.and_not(&w).iter().map(RowId::new).collect()
}

/// The estimate of `Txn::bitmap_estimate` from the captured roots and the write set's rows of
/// the table (`own`); `None` for a scan without a condition.
pub fn bitmap_estimate(roots: &FacetRoots, s: &BitmapScan, own: &[OwnRow<'_>]) -> Option<Estimate> {
    let smallest = s.conds.iter().map(|c| cardinality(roots, c)).min()?;
    let own = own.len() as u64;
    Some(Estimate {
        candidates: smallest + own,
        rows: rows_bound(roots) + own,
    })
}

/// The estimate of `Txn::facet_candidates_estimate` from its plan, the captured roots and the
/// write set's rows of the table (`own`).
pub fn facet_candidates_estimate(
    plan: &FacetPlan,
    roots: &FacetRoots,
    r: &FacetRequest,
    own: &[OwnRow<'_>],
) -> Estimate {
    let rows = rows_bound(roots);
    // Per E, its conditions: every filter, and the selections not on the skipped column.
    let bound = |skip: Option<ColumnId>| {
        r.filters
            .iter()
            .chain(
                r.selections
                    .iter()
                    .filter(|s| Some(plan.column(s.at())) != skip),
            )
            .map(|c| cardinality(roots, c))
            .min()
            .unwrap_or(rows)
            .min(r.rows.as_ref().map_or(u64::MAX, Candidates::len))
    };
    // Item 9: an `E_c` whose column has no selection is `E_all` (the same conditions), so
    // only the counted columns with a selection of their own add a term.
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
    Estimate {
        candidates: sum.min(rows) + own,
        rows: rows + own,
    }
}

/// The rows of the captured roots' table at any covered snapshot, committed: the smallest total
/// of a position's bitmap lengths (every visible row has a bit at every position of every
/// index, ADR-0008).
fn rows_bound(roots: &FacetRoots) -> u64 {
    roots
        .values()
        .flat_map(|root| {
            (0..root.positions.len()).map(|p| {
                root.position(p)
                    .bitmaps
                    .iter()
                    .map(|(_, b)| b.len())
                    .sum::<u64>()
            })
        })
        .min()
        .unwrap_or(0)
}

/// A condition's cardinality in the captured roots: the sum of its values' bitmaps at its
/// position.
fn cardinality(roots: &FacetRoots, c: &FacetSelect) -> u64 {
    let position = roots[&c.index].position(usize::from(c.position));
    c.values
        .iter()
        .filter_map(|v| position.bitmaps.get(v))
        .map(PBitmap::len)
        .sum()
}
