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
//!
//! Phase 24b (ADR 0033; spec "Reads"): a condition or a counted column addresses one
//! **position** of a bitmap index ([`IndexColumn`]), and "index" above reads as "position":
//! `X` is `W` and the union of every involved position's D, each involved index's root is
//! captured once whatever its number of positions, and a rechecked or own row is evaluated by
//! band at a banded position (its code, `BitmapColumn::code_of`).

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{
    Bands, Batch, BitmapColumn, ColumnId, Error, IndexDef, IndexId, Result, Row, RowId, TableDef,
    TableId, Timestamp, Value,
};

use crate::index::merge_batch;
use crate::table::{Projection, TableReader};
use crate::txn::{Txn, WriteOp};
use nexdb_index::pbitmap::{Candidates, PBitmap};
use nexdb_index::rep::LiveRoot;
use nexdb_index::root::{IndexRoot, PositionRoot};
use nexdb_index::source::RowSource;

/// Phase 24b: one position of a bitmap index (ADR 0033: position `p` is the index's `p`-th
/// column, `IndexDef::bitmap_positions`).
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
    /// Phase 24b: the index's position.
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

/// A filtered, disjunctive facet request on one table (ADR 0032 decision 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FacetRequest {
    /// The table.
    pub table: TableId,
    /// Conditions applied to every counted column, its own included (spec review round 1,
    /// M2), and to `matched`.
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
    /// Phase 24b (review round 1 L5): per counted position, in request order, its bands
    /// (`None`: unbanded), so a band number maps to its bounds.
    pub bands: Vec<Option<Bands>>,
    /// Committed rows read for rechecks, `|R − W|` (exit 2): never a clean row, never a row of
    /// the write set.
    pub rows_fetched: usize,
}

/// A conjunction of bitmap conditions on one table (ADR 0032 decision 4): rows whose value
/// meets every condition (each an OR of values, or band numbers, at one index position).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapScan {
    /// The table.
    pub table: TableId,
    /// At least one condition, ANDed.
    pub conds: Vec<FacetSelect>,
}

impl BitmapScan {
    /// The conditions as a facet request's filters (the same validation).
    pub fn as_request(&self) -> FacetRequest {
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
/// and bands (Phase 29c, B13: built without the transaction).
pub struct FacetPlan {
    /// Every involved index (filters, selections, counts), once: one capture each.
    indexes: BTreeMap<IndexId, IndexDef>,
    /// Every involved position, once.
    positions: BTreeMap<IndexColumn, BitmapColumn>,
    /// The involved columns, ascending (the recheck's projection).
    columns: Vec<ColumnId>,
}

impl FacetPlan {
    /// The checks of spec "Errors": every index is a bitmap index of the request's table at
    /// the snapshot with the addressed position, every value admitted by its column's type
    /// (Phase 24b: a band number of `0..=len` at a banded position, M5), at most one selection
    /// per position, at most one position per column, and at least one index.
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
                    // Phase 24b (M5): a band number of `0..=len`.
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
    /// root capture walks them; review of item 3, note 7).
    pub fn indexes(&self) -> &BTreeMap<IndexId, IndexDef> {
        &self.indexes
    }

    fn column(&self, c: IndexColumn) -> ColumnId {
        self.positions[&c].column
    }

    /// A row's code at `c` from its value `v` of `c`'s column: the value, or its band.
    fn code(&self, c: IndexColumn, v: &Value) -> Value {
        self.positions[&c].code_of(v)
    }

    /// Review of items 6a–6c, L2 (debug builds): the caller of `Txn::facet_candidates`
    /// evaluates the conditions on the fetched `columns`, so they must be among them.
    pub fn debug_assert_fetches_conditions(&self, r: &FacetRequest, columns: &[ColumnId]) {
        debug_assert!(
            r.filters
                .iter()
                .chain(&r.selections)
                .all(|s| columns.contains(&self.column(s.at()))),
            "facet_candidates without a condition column: {columns:?}"
        );
    }

    /// Review of items 6a–6c, L3: the planner asks only valid requests (`what` names the
    /// estimate; a debug assertion); `None` for an invalid one.
    pub fn of_estimate(plan: Result<Self>, what: &str) -> Option<Self> {
        debug_assert!(plan.is_ok(), "{what}: {:?}", plan.as_ref().err());
        plan.ok()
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

    /// **Measurement and test only** (Phase 25a item A2, decision log row 27(a)): validates
    /// `r` as a facet request does (`facet_plan`, the checks of spec "Errors") and drops the
    /// plan, so its cost is timed apart from the read. It skips the read guard (the plan reads
    /// only the snapshot's catalog): not an API for anything but that measurement.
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

    /// The table's definition and the plan of `r` (`FacetPlan::new` with the snapshot's
    /// catalog): the table is looked up first, as before any index.
    fn facet_plan(&self, r: &FacetRequest) -> Result<(TableDef, FacetPlan)> {
        let version = self.snapshot.catalog_version;
        let table = self.table_def_unguarded(r.table)?;
        let plan = FacetPlan::new(&table, r, &|i| {
            self.catalog.catalog.index_def(version, i).cloned()
        })?;
        Ok((table, plan))
    }

    /// [`Txn::facet_counts_filtered`]; `wait`: the forced form waits for a re-attach after a
    /// failure (`reattach_wait`), the `try_` form does not.
    pub(crate) fn facet_counts_filtered_unguarded(
        &self,
        r: &FacetRequest,
        wait: bool,
    ) -> Result<FacetCounts> {
        let (table, plan) = self.facet_plan(r)?;
        // One root per involved index, each covering `read_ts` (ADR 0032 decision 3: no common
        // commit needed); `F` and each selection's set.
        let sets = self.facet_sets(&plan, r, wait)?;
        let own = self.own_rows(r.table);
        let counts = facet_counts::<dyn TableReader>(
            &plan,
            &sets,
            r,
            &table,
            self.snapshot.read_ts,
            &own,
            &|| Ok(self.reader_of(r.table)),
        )?;
        // After the recheck read, as before: a failed read counts nothing.
        self.count_index_scan(0, counts.rows_fetched, 0);
        Ok(counts)
    }
}

/// The sets of a validated request (spec "Filtered counts" steps 1–3), shared by the counts,
/// the candidates and their estimates.
pub struct FacetSets<'p> {
    plan: &'p FacetPlan,
    /// One root per involved index (Phase 24b: one capture for all its positions).
    roots: FacetRoots,
    /// `F`, `None`: every row.
    f: Set,
    /// Per selection, its column and set.
    selections: Vec<(ColumnId, Candidates)>,
}

impl<'p> FacetSets<'p> {
    /// `F` and the selections' sets of `plan`'s request `r` from `roots`, one captured root per
    /// involved index (Phase 29c, B13: the transaction captures, the sets are built here).
    pub fn new(plan: &'p FacetPlan, r: &FacetRequest, roots: FacetRoots) -> Self {
        let cond = |s: &FacetSelect| {
            let root: &LiveRoot<IndexRoot> = &roots[&s.index];
            let position = root.position(usize::from(s.position));
            Candidates::or_of(s.values.iter().filter_map(|v| position.bitmaps.get(v)))
        };
        let mut f: Set = None;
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

/// The captured roots of a request, one per involved index (Phase 24b: one capture for all its
/// positions).
pub type FacetRoots = BTreeMap<IndexId, LiveRoot<IndexRoot>>;

/// Phase 29c (B13): a row of the transaction's write set, as the algebra sees it: its id and
/// its image (`None`: deleted).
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

/// Phase 29c (B13): the facet counts of `r` (the algebra of `Txn::facet_counts_filtered`)
/// from its plan, its sets over the captured roots, the write set's rows of the table at the
/// snapshot (`own`, ascending) and the table's committed rows at `read_ts`. `rows` yields the
/// table's reader; it is called only when some committed row needs a recheck, once.
///
/// # Errors
///
/// `rows`' and the recheck read's.
pub fn facet_counts<R: RowSource + ?Sized>(
    plan: &FacetPlan,
    sets: &FacetSets<'_>,
    r: &FacetRequest,
    table: &TableDef,
    read_ts: Timestamp,
    own: &[OwnRow<'_>],
    rows: &dyn Fn() -> Result<std::sync::Arc<R>>,
) -> Result<FacetCounts> {
    // W, and X = W ∪ ⋃ D over every involved position (Phase 24b: not the other positions
    // of an involved index).
    let w = own_set(own);
    let x = sets.dirty(w.clone());
    // E_c per counted position (filters, and the selections not on its column), and E_all.
    let e_counts: Vec<Set> = r
        .counts
        .iter()
        .map(|c| sets.e(Some(plan.column(*c))))
        .collect();
    let e_all = sets.e(None);
    // Clean counts: `|bitmaps_c[v] ∩ (E_c − X)|` per value, `|E_all − X|`.
    let mut columns: Vec<BTreeMap<Value, usize>> = Vec::with_capacity(r.counts.len());
    for (c, e) in r.counts.iter().zip(&e_counts) {
        let clean = e.as_ref().map(|e| e.and_not(&x));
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
    let mut matched = match &e_all {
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
    let reach: Set = e_counts
        .iter()
        .chain(std::iter::once(&e_all))
        .try_fold(Candidates::new(), |acc, e| e.as_ref().map(|e| acc.or(e)));
    let recheck = match reach {
        Some(reach) => x_committed.and(&reach),
        None => x_committed,
    };
    let ids: Vec<RowId> = recheck.iter().map(RowId::new).collect();
    let fetched = if recheck.is_empty() {
        None
    } else {
        // The reader is obtained only for a recheck, as before.
        Some(rows()?.columns(read_ts, &ids, table, &plan.columns)?)
    };
    // Each rechecked or own row, evaluated against every filter and selection: `get(c)`
    // is its value in column `c`, compared by code (Phase 24b, M5: the band at a banded
    // position).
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
    if let Some(batch) = &fetched {
        for j in 0..batch.row_ids.len() {
            evaluate(&|c| batch.columns[at(c)].get(j));
        }
    }
    for own in own {
        if let Some(row) = own.row {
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
        rows_fetched: ids.len(),
        bands: r
            .counts
            .iter()
            .map(|c| plan.positions[c].bands.clone())
            .collect(),
    })
}

/// Phase 29c (B13): what `Txn::bitmap_scan` returns, before the fetch from the store.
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

/// Phase 29c (B13): the rows of `s` (the algebra of `Txn::bitmap_scan`) from its plan, its
/// sets over the captured roots and the write set's rows of the table at the snapshot (`own`,
/// ascending). Rows of `C − ⋃D − W` are exact; those of `(C ∩ ⋃D) − W` are rechecked with one
/// read of the condition columns at `read_ts`; `rows` yields the table's reader and is called
/// only when there is a dirty candidate, once.
///
/// # Errors
///
/// `rows`' and the recheck read's.
pub fn bitmap_scan<'a, R: RowSource + ?Sized>(
    plan: &FacetPlan,
    sets: &FacetSets<'_>,
    s: &BitmapScan,
    table: &TableDef,
    read_ts: Timestamp,
    own: &[OwnRow<'a>],
    rows: &dyn Fn() -> Result<std::sync::Arc<R>>,
) -> Result<ScanRows<'a>> {
    let c = sets.f.clone().expect("a bitmap scan has a condition");
    let w = own_set(own);
    let d = sets.dirty(Candidates::new());
    let committed = c.and_not(&w);
    let dirty = committed.and(&d);
    // Phase 24b (M5): each condition compared by code (band) at its position.
    let meets = |get: &dyn Fn(ColumnId) -> Value| {
        s.conds.iter().all(|c| {
            c.values
                .contains(&plan.code(c.at(), &get(plan.column(c.at()))))
        })
    };
    // The dirty candidates rechecked with one `multi_get` of the condition columns.
    let mut exact = committed.and_not(&d);
    let (rechecked, mut passed) = (dirty.len(), 0_u64);
    if !dirty.is_empty() {
        let ids: Vec<RowId> = dirty.iter().map(RowId::new).collect();
        // The reader is obtained only for a recheck, as before.
        let batch = rows()?.columns(read_ts, &ids, table, &plan.columns)?;
        let at = |c: ColumnId| plan.columns.binary_search(&c).expect("a condition column");
        for (j, id) in batch.row_ids.iter().enumerate() {
            if meets(&|c| batch.columns[at(c)].get(j)) {
                exact.insert(id.sequence);
                passed += 1;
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

/// Phase 29c (B13): the committed candidates of `r` (the algebra of
/// `Txn::facet_candidates`), the rows of `⋃_c E_c ∪ E_all` outside the write set (`own`),
/// ascending; every row of the captured bitmaps when some `E` has no condition.
pub fn facet_candidates(
    plan: &FacetPlan,
    sets: &FacetSets<'_>,
    r: &FacetRequest,
    own: &[OwnRow<'_>],
) -> Vec<RowId> {
    let reach = match sets.reach(r) {
        Some(reach) => reach,
        // Every visible row has the bit of its value at every position (ADR 0008).
        None => {
            let first = *plan.positions.keys().next().expect("at least one position");
            Candidates::or_of(sets.position(first).bitmaps.iter().map(|(_, b)| b))
        }
    };
    let w = own_set(own);
    reach.and_not(&w).iter().map(RowId::new).collect()
}

/// Phase 29c (B13): the estimate of `Txn::bitmap_estimate` from the captured roots and the
/// write set's rows of the table (`own`); `None` for a scan without a condition.
pub fn bitmap_estimate(roots: &FacetRoots, s: &BitmapScan, own: &[OwnRow<'_>]) -> Option<Estimate> {
    let smallest = s.conds.iter().map(|c| cardinality(roots, c)).min()?;
    let own = own.len() as u64;
    Some(Estimate {
        candidates: smallest + own,
        rows: rows_bound(roots) + own,
    })
}

/// Phase 29c (B13): the estimate of `Txn::facet_candidates_estimate` from its plan, the
/// captured roots and the write set's rows of the table (`own`).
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

impl Txn<'_> {
    /// Captures every involved root of `plan` (`wait`: the forced reads' re-attach wait) and
    /// builds `F` and the selections' sets.
    fn facet_sets<'p>(
        &self,
        plan: &'p FacetPlan,
        r: &FacetRequest,
        wait: bool,
    ) -> Result<FacetSets<'p>> {
        let mut roots = BTreeMap::new();
        #[cfg(feature = "testing")]
        let hook = self.engine.config.test.facet_capture.as_ref();
        for (i, def) in plan.indexes() {
            #[cfg(feature = "testing")]
            if let Some(hook) = hook {
                hook.run(*i, crate::testing::FacetCapture::Before);
            }
            roots.insert(*i, self.index_capture(def, wait)?);
            self.engine
                .index_stats
                .facet_root_captures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "testing")]
            if let Some(hook) = hook {
                hook.run(*i, crate::testing::FacetCapture::After);
            }
        }
        Ok(FacetSets::new(plan, r, roots))
    }

    /// The write set's rows of `t`, ascending, with their images (`None`: deleted).
    fn own_rows(&self, t: TableId) -> Vec<OwnRow<'_>> {
        self.writes
            .range((t, RowId::new(0))..)
            .take_while(|((table, _), _)| *table == t)
            .map(|((_, id), op)| OwnRow {
                id: *id,
                row: match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                        Some(row)
                    }
                    WriteOp::Delete(..) => None,
                },
            })
            .collect()
    }

    /// Phase 24 (ADR 0032 decision 4): the rows whose values meet every condition of `s`, as a
    /// batch of `columns` (table columns, in this order), `RowId` order, at the snapshot with
    /// this transaction's writes overlaid (Invariant 1: the rows a filtered scan returns).
    /// Rows of `C − ⋃D − W` are exact; those of `(C ∩ ⋃D) − W` are rechecked with one
    /// `multi_get` of the condition columns; the write set's rows are taken from their own
    /// images. The values come from the table's store (as [`Txn::index_scan`]; Phase 25b, ADR
    /// 0035 decision 6: no projection fetch source).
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
        let (table, plan) = self.facet_plan(&r)?;
        let sets = self.facet_sets(&plan, &r, wait)?;
        let own = self.own_rows(s.table);
        let scan = bitmap_scan::<dyn TableReader>(
            &plan,
            &sets,
            s,
            &table,
            self.snapshot.read_ts,
            &own,
            &|| Ok(self.reader_of(s.table)),
        )?;
        // The columns, from the table's store.
        let authority = self.reader_of(s.table);
        let fetched = self.fetch_from_store(&*authority, &table, &scan.ids, columns)?;
        self.count_index_scan(
            usize::try_from(scan.committed).unwrap_or(usize::MAX),
            usize::try_from(scan.rechecked).unwrap_or(usize::MAX),
            usize::try_from(scan.rechecked - scan.passed).unwrap_or(usize::MAX),
        );
        Ok(merge_batch(fetched, &scan.own, &table, columns))
    }

    /// The captured roots of `plan` without waiting, each counted in
    /// `IndexStats::estimate_captures`; `None` if one does not cover the snapshot now.
    fn estimate_roots(&self, plan: &FacetPlan) -> Option<FacetRoots> {
        let mut roots = BTreeMap::new();
        for (i, def) in plan.indexes() {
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
        let plan = self.facet_plan(&s.as_request()).map(|(_, plan)| plan);
        let plan = FacetPlan::of_estimate(plan, "bitmap_estimate of an invalid scan")?;
        let roots = self.estimate_roots(&plan)?;
        let own = self.own_rows(s.table);
        bitmap_estimate(&roots, s, &own)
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
            let (table, plan) = self.facet_plan(r)?;
            plan.debug_assert_fetches_conditions(r, columns);
            let sets = self.facet_sets(&plan, r, wait)?;
            let own = self.own_rows(r.table);
            let ids = facet_candidates(&plan, &sets, r, &own);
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
            let own = images(&own);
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
        let plan = self.facet_plan(r).map(|(_, plan)| plan);
        let plan = FacetPlan::of_estimate(plan, "facet_candidates_estimate of an invalid request")?;
        let roots = self.estimate_roots(&plan)?;
        let own = self.own_rows(r.table);
        Some(facet_candidates_estimate(&plan, &roots, r, &own))
    }
}

/// The rows of the captured roots' table at any covered snapshot, committed: the smallest total
/// of a position's bitmap lengths (every visible row has a bit at every position of every
/// index, ADR 0008).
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
