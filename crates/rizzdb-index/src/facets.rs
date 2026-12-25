//! Filtered facet counts and bitmap scans over a table's bitmap indexes (ADR-0032, ADR-0033):
//! the request types, the validated plan, the sets over the captured roots and the algebra of
//! the counts, the bitmap scan, the candidates and their estimates (built without the
//! transaction). The engine's transaction keeps the read guard, the catalog lookups, the root
//! capture, the write-set walk, the fetch from the store and the merge.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use rizzdb_core::{
    Bands, BitmapColumn, ColumnId, Error, IndexDef, IndexId, Result, Row, RowId, TableDef, TableId,
    Value,
};

use crate::pbitmap::Candidates;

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

/// One position's condition: either rows whose value at the position (its band, a `Value::Int64`
/// band number, at a banded position) is any of `values` (OR), or — when `range` is `Some` —
/// non-NULL codes falling within `(lower, upper)` (`ADR-0083` level-tree range evaluation).
#[derive(Clone, Debug, PartialEq, Eq)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub struct FacetSelect {
    /// A bitmap index of the request's table.
    pub index: IndexId,
    /// The index's position.
    pub position: u8,
    /// The values or band numbers (OR) when `range` is `None`.
    pub values: Vec<Value>,
    /// Optional value/band range predicate `(lower, upper)` excluding `Value::Null`.
    pub range: Option<(Bound<Value>, Bound<Value>)>,
}

impl FacetSelect {
    /// The condition `values` on position `position` of `index`.
    pub fn new(index: IndexId, position: u8, values: Vec<Value>) -> Self {
        Self {
            index,
            position,
            values,
            range: None,
        }
    }

    /// The range condition `(lower, upper)` (excluding `NULL`) on position `position` of `index`.
    pub fn range(index: IndexId, position: u8, lower: Bound<Value>, upper: Bound<Value>) -> Self {
        Self {
            index,
            position,
            values: Vec::new(),
            range: Some((lower, upper)),
        }
    }

    /// The addressed position.
    pub fn at(&self) -> IndexColumn {
        IndexColumn::new(self.index, self.position)
    }

    /// Whether encoded position value `code` satisfies this condition.
    pub fn matches(&self, code: &Value) -> bool {
        match &self.range {
            None => self.values.contains(code),
            Some((lower, upper)) => {
                if *code == Value::Null {
                    return false;
                }
                let lo_ok = match lower {
                    Bound::Unbounded => true,
                    Bound::Included(v) => code >= v,
                    Bound::Excluded(v) => code > v,
                };
                if !lo_ok {
                    return false;
                }
                match upper {
                    Bound::Unbounded => true,
                    Bound::Included(v) => code <= v,
                    Bound::Excluded(v) => code < v,
                }
            }
        }
    }
}

/// A filtered, disjunctive facet request on one table (ADR-0032 decision 1).
#[derive(Clone, Debug, PartialEq)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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

/// A validated request: per involved index its definition, per involved position its column
/// and bands (built without the transaction).
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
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
            .map(|s| (s.at(), Some(s)))
            .chain(r.counts.iter().map(|c| (*c, None)));
        for (at, select) in all {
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
            if let Some(sel) = select {
                let data_type = table.columns[column.index()].data_type;
                let check_val = |v: &Value| -> bool {
                    match &position.bands {
                        // A band number of `0..=len`.
                        Some(b) => matches!(
                            v,
                            Value::Int64(n) if usize::try_from(*n).is_ok_and(|n| n <= b.len())
                        ),
                        None => data_type.admits(v),
                    }
                };
                let bad: Option<&Value> = match &sel.range {
                    Some((lo, hi)) => [lo, hi].into_iter().find_map(|b| match b {
                        Bound::Included(v) | Bound::Excluded(v) => {
                            (*v == Value::Null || !check_val(v)).then_some(v)
                        }
                        Bound::Unbounded => None,
                    }),
                    None => sel.values.iter().find(|v| !check_val(v)),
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

/// A row of the transaction's write set, as the algebra sees it: its id and its image (`None`:
/// deleted).
#[derive(Clone, Copy, Debug)]
pub struct OwnRow<'a> {
    /// The row.
    pub id: RowId,
    /// Its image in the write set (insert, update, patch); `None` for a delete.
    pub row: Option<&'a Row>,
}

/// The write set's images (inserts, updates, patches), ascending: what a merge adds.
pub fn images<'a>(own: &[OwnRow<'a>]) -> Vec<(RowId, &'a Row)> {
    own.iter()
        .filter_map(|own| own.row.map(|row| (own.id, row)))
        .collect()
}

/// What `Txn::bitmap_scan` returns, before the fetch from the store.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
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
