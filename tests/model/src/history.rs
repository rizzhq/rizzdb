//! Random transaction histories and their execution against the model.
//!
//! A history is one fully deterministic interleaving of transactions on the `items` table.
//! Phase 2 replays the same [`Op`]s against the engine and compares [`OpResult`]s.

use std::collections::{HashMap, HashSet};
use std::ops::{Bound, Range};
use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, Json, KeyRange, Row, RowId, Snapshot, TableDef, TableId,
    Timestamp, Value, ValueRange,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::query::{Expected, evaluate, matches};
use crate::{Model, ModelTxn, TableDefInput};
use nexdb_core::query::{
    Agg, Expr, Order, Query, ResultSet, avg, col, count, count_star, lit, max, min, sum,
};

/// Generator settings.
#[derive(Clone, Debug)]
pub struct HistoryConfig {
    /// Number of transactions in the history.
    pub transactions: usize,
    /// Maximum number of concurrently open transactions.
    pub max_open: usize,
    /// Number of data ops per transaction (before its commit or abort).
    pub ops_per_txn: Range<usize>,
    /// Keys are drawn uniformly from `0..key_space`.
    pub key_space: i64,
    /// Probability that a transaction ends with abort instead of commit.
    pub abort_ratio: f64,
    /// Probability that a transaction is read-only.
    pub read_only_ratio: f64,
    /// Probability of an [`Op::Gc`] at each step. With 0 the generator draws no extra random
    /// numbers, so histories are identical to those generated before `Op::Gc` existed.
    pub gc_ratio: f64,
    /// Probability that a generated `Scan` becomes an [`Op::ScanRange`]. With 0 no extra random
    /// number is drawn.
    pub range_ratio: f64,
    /// Probability that a generated `Scan` becomes an [`Op::ScanProjection`]; also drives
    /// `Pump` and `Compact` ops. With 0 no extra random number is drawn and no projection exists.
    pub projection_ratio: f64,
    /// Probability that a generated `Scan` becomes an [`Op::IndexLookup`] or [`Op::Facets`] on
    /// `items.category`; also drives `RebuildIndex` (and `Pump` without projections). With 0 no
    /// extra random number is drawn and no index exists.
    pub index_ratio: f64,
    /// Probability that a generated `Scan` becomes an [`Op::Query`] (Phase 6); also makes most
    /// generated values small integers. With 0 no extra random number is drawn.
    pub query_ratio: f64,
    /// Generates inserts in place of updates and deletes (Phase 8: the append-only columnar
    /// test authority). With `false` no extra random number is drawn.
    pub insert_only: bool,
    /// Phase 16: probability of an [`Op::AlterItems`] at each step (add, rename or drop of a
    /// column of `items`: never `id`, `category` or `value`, which the history's projection
    /// and index use). With 0 no extra random number is drawn.
    pub ddl_ratio: f64,
    /// Phase 21: probability that a generated `Scan` becomes an [`Op::GetMany`]. With 0 no
    /// extra random number is drawn.
    pub get_many_ratio: f64,
    /// Phase 22 (item 10): probability that a data op is one on the `lines` table (composite
    /// key `(order_id, line)`, the new types; inserts, updates, patches, deletes, point reads,
    /// prefix and two-component ranges, queries with `query_ratio`) or a patch of `items`.
    /// With 0 no extra random number is drawn and no `lines` table exists.
    pub lines_ratio: f64,
    /// Phase 23 (item 10): probability that a generated `Scan` becomes an ordered-index read
    /// ([`Op::IndexRead`], [`Op::GetByUnique`]) of a live slot ([`ordered_slot`]); a sixteenth
    /// of it is the probability of an ordered-index DDL op at each step ([`Op::CreateOrdered`]
    /// of a slot not live, else [`Op::DropOrdered`]; and once [`Op::DropItemsProjection`] with
    /// projections). It also narrows most `items.value`s to `-8..8`. With 0 no extra random
    /// number is drawn.
    pub ordered_ratio: f64,
    /// Phase 24 (item 7): probability that a generated `Scan` becomes a filtered facet count
    /// ([`Op::FacetCounts`]) or a bitmap scan ([`Op::BitmapQuery`]) over the history's bitmap
    /// indexes: `items(category)`, and with `lines_ratio` also `lines(sku)` and `lines(day)`.
    /// Phase 24b (exit 7): with `lines_ratio`, also the `lines` facet index's positions
    /// ([`FacetTable::LinesFacet`]), created and dropped by [`Op::CreateFacet`] and
    /// [`Op::DropFacet`] (`facet_ratio / 40` per step). With 0 no extra random number is drawn.
    pub facet_ratio: f64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            transactions: 50,
            max_open: 4,
            ops_per_txn: 1..6,
            key_space: 16,
            abort_ratio: 0.1,
            read_only_ratio: 0.2,
            gc_ratio: 0.0,
            range_ratio: 0.0,
            projection_ratio: 0.0,
            index_ratio: 0.0,
            query_ratio: 0.0,
            insert_only: false,
            ddl_ratio: 0.0,
            get_many_ratio: 0.0,
            lines_ratio: 0.0,
            ordered_ratio: 0.0,
            facet_ratio: 0.0,
        }
    }
}

/// Non-key column values of an `items` row. Equality compares `value` by bits, so NaN equals
/// itself and generated histories can be compared.
#[derive(Clone, Debug)]
pub struct RowSpec {
    /// `category` (NOT NULL).
    pub category: Arc<str>,
    /// `value`, `None` = NULL.
    pub value: Option<f64>,
    /// `payload` JSON text, `None` = NULL.
    pub payload: Option<String>,
}

impl PartialEq for RowSpec {
    fn eq(&self, other: &Self) -> bool {
        self.category == other.category
            && self.value.map(f64::to_bits) == other.value.map(f64::to_bits)
            && self.payload == other.payload
    }
}

impl RowSpec {
    /// Phase 16: the `items` row for `key` under `def` (the writing transaction's definition):
    /// a dropped slot holds `Null`, a slot added after creation a value derived from `key`
    /// (`Null` for every third key if nullable). `None`: the creation's four slots.
    ///
    /// # Panics
    ///
    /// As [`RowSpec::to_row`].
    pub fn to_row_for(&self, def: Option<&nexdb_core::TableDef>, key: i64) -> Row {
        let base = self.to_row(key);
        let Some(def) = def else {
            return base;
        };
        let values = (0..def.columns.len())
            .map(|i| {
                let c = ColumnId::new(u16::try_from(i).expect("slots fit u16"));
                if def.is_dropped(c) {
                    Value::Null
                } else if i < base.values().len() {
                    base.values()[i].clone()
                } else if def.columns[i].nullable && key % 3 == 0 {
                    Value::Null
                } else {
                    Value::Int64(key * 7 + i as i64)
                }
            })
            .collect();
        Row::new(values)
    }

    /// The `items` row for `key`.
    ///
    /// # Panics
    ///
    /// Panics if `payload` is not valid JSON.
    pub fn to_row(&self, key: i64) -> Row {
        Row::new(vec![
            Value::Int64(key),
            Value::Text(self.category.clone()),
            self.value.map_or(Value::Null, Value::float),
            self.payload
                .as_deref()
                .map_or(Value::Null, |p| Value::Json(Json::parse(p).unwrap())),
        ])
    }
}

/// Phase 22: the non-key values of a `lines` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineSpec {
    /// `sku` (a short text with NULs and shared prefixes).
    pub sku: u8,
    /// `qty`.
    pub qty: i64,
    /// `price` in cents (`Decimal(12, 2)` units).
    pub cents: i64,
    /// `day` (days since 1970-01-01).
    pub day: i32,
    /// `at` (microseconds), `None` = NULL.
    pub at: Option<i64>,
    /// Phase 24b: `placed` (microseconds, NOT NULL; banded in the `lines` facet index).
    pub placed: i64,
}

/// The `lines` table's skus (embedded NULs, shared prefixes, the empty string).
pub const SKUS: [&str; 5] = ["a", "a\0", "ab", "", "b\0b"];

impl LineSpec {
    /// The `lines` row of `(order, line)`.
    ///
    /// # Panics
    ///
    /// Panics for values out of their types' ranges (the generator draws valid ones).
    pub fn to_row(&self, order: i64, line: i64) -> Row {
        Row::new(vec![
            Value::Int64(order),
            Value::Int64(line),
            Value::text(SKUS[usize::from(self.sku) % SKUS.len()]),
            Value::Int64(self.qty),
            Value::decimal(self.cents, 2).unwrap(),
            Value::date_days(self.day).unwrap(),
            self.at
                .map_or(Value::Null, |us| Value::timestamp_micros(us).unwrap()),
            Value::timestamp_micros(self.placed).unwrap(),
        ])
    }
}

/// Phase 22 (code review of item 10, M1): the `codes` table's key texts (empty, embedded NULs,
/// shared prefixes, `ÿ` and the largest code point, whose UTF-8 bytes are `C3 BF` and
/// `F4 8F BF BF`).
pub const CODE_TEXTS: [&str; 8] = [
    "",
    "a",
    "a\0",
    "a\0b",
    "a\u{ff}",
    "\u{ff}",
    "\u{10ffff}",
    "b",
];

/// The `codes` table's key days (two before the epoch).
pub const CODE_DAYS: [i32; 5] = [-36_525, -1, 0, 1, 20_000];

/// The `codes` key `(CODE_TEXTS[code], CODE_DAYS[day])` (indices taken modulo the lengths).
///
/// # Panics
///
/// Never (the days are valid dates).
pub fn code_key(code: u8, day: u8) -> Vec<Value> {
    vec![
        Value::text(CODE_TEXTS[usize::from(code) % CODE_TEXTS.len()]),
        Value::date_days(CODE_DAYS[usize::from(day) % CODE_DAYS.len()]).unwrap(),
    ]
}

/// A bound on a `codes` key prefix: a code alone, or a code and a day (indices).
pub type CodeBound = Bound<(u8, Option<u8>)>;

/// The values of a [`CodeBound`].
pub fn code_bound(b: &CodeBound) -> Bound<Vec<Value>> {
    let values = |(c, d): &(u8, Option<u8>)| {
        let k = code_key(*c, d.unwrap_or(0));
        if d.is_some() { k } else { k[..1].to_vec() }
    };
    match b {
        Bound::Included(p) => Bound::Included(values(p)),
        Bound::Excluded(p) => Bound::Excluded(values(p)),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Phase 22: the row an [`Op::UpdateColumns`] patches.
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchTarget {
    /// The `items` row with this `id`.
    Items { key: i64 },
    /// The `lines` row with this key.
    Lines { order: i64, line: i64 },
    /// The `codes` row with key [`code_key`]`(code, day)`.
    Codes { code: u8, day: u8 },
}

/// Phase 24 (item 7): the table of a facet op and its bitmap-indexed columns: `items`
/// (`category`) or `lines` (`sku`, `day`; both NOT NULL, so `lines` requests span two
/// indexes). Phase 24b (exit 7): `LinesFacet`, the five positions of the `lines` facet index
/// (`sku`, and `qty`, `price`, `day` and `placed` banded at [`facet_bounds`]), created and
/// dropped by [`Op::CreateFacet`] and [`Op::DropFacet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FacetTable {
    /// `items`, index on `category`.
    Items,
    /// `lines`, indexes on `sku` and `day`.
    Lines,
    /// `lines`, the facet index's positions.
    LinesFacet,
}

impl FacetTable {
    /// The indexed column slots, by position (a [`FacetCond`] names a position).
    pub fn columns(self) -> &'static [usize] {
        match self {
            FacetTable::Items => &[1],
            FacetTable::Lines => &[2, 5],
            FacetTable::LinesFacet => &[2, 3, 4, 5, 7],
        }
    }

    /// The code a row's value `v` has at position `p`: the value, or at a banded position of
    /// the facet index its band, by the model's own search ([`band_of`]).
    pub fn code(self, p: u8, v: &Value) -> Value {
        match self {
            FacetTable::LinesFacet => match facet_bounds(p) {
                Some(bounds) => Value::Int64(band_of(&bounds, v)),
                None => v.clone(),
            },
            _ => v.clone(),
        }
    }

    /// The `lines` table holds this facet's columns.
    pub fn on_lines(self) -> bool {
        self != FacetTable::Items
    }
}

/// Phase 24b: the bounds of position `p` of the `lines` facet index (`None`: unbanded):
/// `qty` (`Int64`) at 0, 5, 10; `price` (`Decimal(12, 2)`) at 0.00, 50.00, 100.00; `day`
/// (`Date`) at day 0 and 7; `placed` (`Timestamp`) at 0 s and 50 s.
///
/// # Panics
///
/// Never (the bounds are valid values).
pub fn facet_bounds(p: u8) -> Option<Vec<Value>> {
    Some(match p {
        1 => vec![Value::Int64(0), Value::Int64(5), Value::Int64(10)],
        2 => [0, 5_000, 10_000]
            .iter()
            .map(|c| Value::decimal(*c, 2).unwrap())
            .collect(),
        3 => vec![Value::date_days(0).unwrap(), Value::date_days(7).unwrap()],
        4 => vec![
            Value::timestamp_micros(0).unwrap(),
            Value::timestamp_micros(50_000_000).unwrap(),
        ],
        _ => return None,
    })
}

/// Phase 24b: the band of `v` under `bounds` by a linear search (the number of bounds at or
/// below it; `Value` order is SQL order for the bandable types), independent of
/// `Bands::band_of`.
pub fn band_of(bounds: &[Value], v: &Value) -> i64 {
    let mut n = 0;
    for b in bounds {
        if b <= v {
            n += 1;
        }
    }
    n
}

/// Phase 24: one condition of a facet op: a position in [`FacetTable::columns`] and the values
/// (OR).
pub type FacetCond = (u8, Vec<Value>);

/// Phase 24: a facet op's answer: `matched`, and per counted position its `(value, rows)` in
/// value order, no zeros.
pub type FacetAnswer = (usize, Vec<Vec<(Value, usize)>>);

/// Phase 24 (item 7): the disjunctive facet counts of `rows` (a snapshot's visible rows, own
/// writes included), computed from the rows alone: per counted position the rows under every
/// filter and every selection on another position, and `matched` under all of them.
pub fn facet_counts_of(
    rows: &[(RowId, Row)],
    table: FacetTable,
    filters: &[FacetCond],
    selections: &[FacetCond],
    counts: &[u8],
) -> FacetAnswer {
    let slot = |p: u8| table.columns()[usize::from(p)];
    let code = |row: &Row, p: u8| table.code(p, &row.values()[slot(p)]);
    let holds = |row: &Row, (p, vs): &FacetCond| vs.contains(&code(row, *p));
    let filtered = |row: &Row| filters.iter().all(|f| holds(row, f));
    let matched = rows
        .iter()
        .filter(|(_, row)| filtered(row) && selections.iter().all(|s| holds(row, s)))
        .count();
    let columns = counts
        .iter()
        .map(|&c| {
            let mut out: std::collections::BTreeMap<Value, usize> = Default::default();
            for (_, row) in rows {
                if filtered(row)
                    && selections
                        .iter()
                        .filter(|s| s.0 != c)
                        .all(|s| holds(row, s))
                {
                    *out.entry(code(row, c)).or_default() += 1;
                }
            }
            out.into_iter().collect()
        })
        .collect();
    (matched, columns)
}

/// One step of a history. `txn` numbers transactions in begin order; `key` is the `id`
/// primary key.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Begin transaction `txn`.
    Begin { txn: u32 },
    /// Insert the row with `key`.
    Insert { txn: u32, key: i64, row: RowSpec },
    /// Update the row with `key`, if visible.
    Update { txn: u32, key: i64, row: RowSpec },
    /// Delete the row with `key`, if visible.
    Delete { txn: u32, key: i64 },
    /// Read the row with `key`.
    GetByPk { txn: u32, key: i64 },
    /// Read the whole table.
    Scan { txn: u32 },
    /// Read a primary-key range; results in key order.
    ScanRange {
        txn: u32,
        lower: Bound<i64>,
        upper: Bound<i64>,
    },
    /// Scan the `items(id, category, value)` projection, optionally filtered on `value`.
    ScanProjection {
        txn: u32,
        filter: Option<(Bound<f64>, Bound<f64>)>,
    },
    /// Rows with this category, through the `items.category` index; results in `RowId` order.
    IndexLookup { txn: u32, category: u8 },
    /// Row counts per category, through the index.
    Facets { txn: u32 },
    /// Reset and rebuild the index (a no-op for the model).
    RebuildIndex,
    /// A logical query on `items` (Phase 6).
    Query { txn: u32, query: Box<Query> },
    /// Run maintenance steps (a no-op for the model).
    Pump { steps: u32 },
    /// Request a projection compaction (a no-op for the model).
    Compact,
    /// Commit.
    Commit { txn: u32 },
    /// Abort.
    Abort { txn: u32 },
    /// Garbage-collect old versions (a no-op for the model).
    Gc,
    /// Phase 16: `ADD`, `RENAME` or `DROP COLUMN` of `items` (auto-commit DDL).
    AlterItems { change: nexdb_core::SchemaChange },
    /// Phase 21: a batched point read of the `RowId`s every earlier `Insert` result of the
    /// history returned (live, deleted, updated, aborted) plus one never allocated, every
    /// `step`-th of them; with `columns`, projected to `id` and `category`. Results in `RowId`
    /// order.
    GetMany { txn: u32, step: u8, columns: bool },
    /// Phase 22: insert the `lines` row `(order, line)`.
    LineInsert {
        txn: u32,
        order: i64,
        line: i64,
        spec: LineSpec,
    },
    /// Phase 22: update the `lines` row `(order, line)` (full image), if visible.
    LineUpdate {
        txn: u32,
        order: i64,
        line: i64,
        spec: LineSpec,
    },
    /// Phase 22: delete the `lines` row `(order, line)`, if visible.
    LineDelete { txn: u32, order: i64, line: i64 },
    /// Phase 22: read the `lines` row `(order, line)` by its composite key.
    LineGet { txn: u32, order: i64, line: i64 },
    /// Phase 22: `update_columns` of a row (by key), if visible: `slots` of `items`
    /// (`category`, `value`) or of `lines` (`sku`, `qty`, `price`, `day`, `at`).
    UpdateColumns {
        txn: u32,
        target: PatchTarget,
        slots: Vec<(u16, Value)>,
    },
    /// Phase 22: the `lines` rows of one order (a one-component prefix range), in key order.
    ScanPrefix { txn: u32, order: i64 },
    /// Phase 22: a `lines` key range with bounds on prefixes of one or two components, in key
    /// order.
    LinesScanRange {
        txn: u32,
        lower: Bound<Vec<i64>>,
        upper: Bound<Vec<i64>>,
    },
    /// Phase 22 (code review of item 10, M1): insert the `codes` row [`code_key`]`(code, day)`
    /// with `n` (`None` = NULL).
    CodeInsert {
        txn: u32,
        code: u8,
        day: u8,
        n: Option<i64>,
    },
    /// Phase 22: delete that `codes` row, if visible.
    CodeDelete { txn: u32, code: u8, day: u8 },
    /// Phase 22: read that `codes` row by its key.
    CodeGet { txn: u32, code: u8, day: u8 },
    /// Phase 22: the `codes` rows of one code (a `Text` prefix range), in key order.
    CodeScanPrefix { txn: u32, code: u8 },
    /// Phase 22: a `codes` key range with bounds on a code or a code and a day, in key order.
    CodeScanRange {
        txn: u32,
        lower: CodeBound,
        upper: CodeBound,
    },
    /// Phase 23: creates the ordered index of `slot` ([`ordered_slot`]) and waits until it is
    /// ready (auto-commit DDL; a unique build over duplicates fails and drops it).
    CreateOrdered { slot: u8 },
    /// Phase 23: drops the ordered index of `slot` (its latest create).
    DropOrdered { slot: u8 },
    /// Phase 23: drops the `items` projection.
    DropItemsProjection,
    /// Phase 23: the entries (or rows) of `slot`'s index whose first `eq.len()` components
    /// equal `eq` and whose next one lies in the bounds (`KeyRange::index`), in index order,
    /// at most `limit`.
    IndexRead {
        txn: u32,
        slot: u8,
        eq: Vec<Value>,
        lower: Bound<Value>,
        upper: Bound<Value>,
        limit: Option<usize>,
        rows: bool,
    },
    /// Phase 23: the row of a unique slot's index holding the full tuple.
    GetByUnique {
        txn: u32,
        slot: u8,
        tuple: Vec<Value>,
    },
    /// Phase 24 (item 7): filtered, disjunctive facet counts over `table`'s bitmap indexes
    /// (`Txn::facet_counts_filtered`): filters applied to every count, selections excluded
    /// from their own position's counts, `matched` under all.
    FacetCounts {
        txn: u32,
        table: FacetTable,
        filters: Vec<FacetCond>,
        selections: Vec<FacetCond>,
        counts: Vec<u8>,
    },
    /// Phase 24 (item 7): the rows meeting every condition (`Txn::bitmap_scan`), in `RowId`
    /// order.
    BitmapQuery {
        txn: u32,
        table: FacetTable,
        conds: Vec<FacetCond>,
    },
    /// Phase 24b (exit 7): creates the `lines` facet index ([`FacetTable::LinesFacet`]) and
    /// waits until it is ready (DDL).
    CreateFacet,
    /// Phase 24b: drops the latest `lines` facet index (DDL).
    DropFacet,
}

/// Phase 23: an ordered-index read's bounds as values (`Op::IndexRead`): the entries whose
/// first `eq.len()` components equal `eq` and whose next component, never NULL unless `eq`
/// covers every column, lies within `lower`..`upper` (`KeyRange::index`'s meaning; review of
/// items 10–11, M-2: the model evaluates them on values, an engine target encodes them).
#[derive(Clone, Copy, Debug)]
pub struct IndexBounds<'a> {
    /// The equality prefix.
    pub eq: &'a [Value],
    /// The lower bound on the next component.
    pub lower: Bound<&'a Value>,
    /// The upper bound on the next component.
    pub upper: Bound<&'a Value>,
}

impl IndexBounds<'_> {
    /// The errors `KeyRange::index` gives for these bounds over `k` columns, stated on values:
    /// `ArityMismatch` for an `eq` longer than `k` or covering all `k` with a bound,
    /// `NullViolation` (the component's position) for NULL in `eq`, then in a bound.
    ///
    /// # Errors
    ///
    /// As described.
    pub fn check(&self, k: usize) -> Result<(), Error> {
        let m = self.eq.len();
        let bounded =
            !matches!(self.lower, Bound::Unbounded) || !matches!(self.upper, Bound::Unbounded);
        if m > k || (m == k && bounded) {
            return Err(Error::ArityMismatch {
                expected: k,
                actual: m + usize::from(bounded),
            });
        }
        let null_at = |i: usize| Error::NullViolation {
            column: ColumnId::new(u16::try_from(i).expect("few columns")),
        };
        if let Some(i) = self.eq.iter().position(|v| matches!(v, Value::Null)) {
            return Err(null_at(i));
        }
        let null = |b: Bound<&Value>| {
            matches!(
                b,
                Bound::Included(Value::Null) | Bound::Excluded(Value::Null)
            )
        };
        if null(self.lower) || null(self.upper) {
            return Err(null_at(m));
        }
        Ok(())
    }

    /// Whether an entry with `tuple` is within the bounds (assumes [`Self::check`] passed):
    /// the prefix equal, and the next component non-NULL and within the bounds under the
    /// values' total order (one NaN, no −0.0: `Value::float` is canonical).
    pub fn contains(&self, tuple: &[Value]) -> bool {
        let m = self.eq.len();
        if tuple[..m] != *self.eq {
            return false;
        }
        let Some(next) = tuple.get(m) else {
            return true;
        };
        if matches!(next, Value::Null) {
            return false;
        }
        let above = match self.lower {
            Bound::Unbounded => true,
            Bound::Included(v) => next >= v,
            Bound::Excluded(v) => next > v,
        };
        let below = match self.upper {
            Bound::Unbounded => true,
            Bound::Included(v) => next <= v,
            Bound::Excluded(v) => next < v,
        };
        above && below
    }

    /// The engine's encoded range of these bounds over `cols` (`KeyRange::index`).
    ///
    /// # Errors
    ///
    /// As `KeyRange::index`.
    pub fn key_range(&self, cols: &[nexdb_core::IndexColumn]) -> Result<KeyRange, Error> {
        KeyRange::index(cols, self.eq, self.lower, self.upper)
    }
}

/// Phase 23 (item 10): the ordered index of a history slot: its table, columns and
/// uniqueness. 0: unique `items(value)` (a nullable `Float64`); 1: `items(category, value)`;
/// 2: `lines(day, sku)` (`Date`, `Text`); 3: unique `codes(n)` (a nullable `Int64`). Slots 2
/// and 3 exist only in histories with `lines` and `codes`.
pub fn ordered_slot(slot: u8) -> (&'static str, Vec<ColumnId>, bool) {
    match slot {
        0 => (ITEMS, vec![ColumnId::new(2)], true),
        1 => (ITEMS, vec![ColumnId::new(1), ColumnId::new(2)], false),
        2 => (LINES, vec![ColumnId::new(5), ColumnId::new(2)], false),
        3 => (CODES, vec![ColumnId::new(2)], true),
        _ => panic!("no ordered-index slot {slot}"),
    }
}

impl Op {
    /// The transaction this op belongs to (`None` for [`Op::Gc`]).
    pub fn txn(&self) -> Option<u32> {
        Some(match self {
            Op::Begin { txn }
            | Op::Insert { txn, .. }
            | Op::Update { txn, .. }
            | Op::Delete { txn, .. }
            | Op::GetByPk { txn, .. }
            | Op::Scan { txn }
            | Op::ScanRange { txn, .. }
            | Op::ScanProjection { txn, .. }
            | Op::IndexLookup { txn, .. }
            | Op::Facets { txn }
            | Op::Query { txn, .. }
            | Op::GetMany { txn, .. }
            | Op::LineInsert { txn, .. }
            | Op::LineUpdate { txn, .. }
            | Op::LineDelete { txn, .. }
            | Op::LineGet { txn, .. }
            | Op::UpdateColumns { txn, .. }
            | Op::ScanPrefix { txn, .. }
            | Op::LinesScanRange { txn, .. }
            | Op::CodeInsert { txn, .. }
            | Op::CodeDelete { txn, .. }
            | Op::CodeGet { txn, .. }
            | Op::CodeScanPrefix { txn, .. }
            | Op::CodeScanRange { txn, .. }
            | Op::IndexRead { txn, .. }
            | Op::GetByUnique { txn, .. }
            | Op::FacetCounts { txn, .. }
            | Op::BitmapQuery { txn, .. }
            | Op::Commit { txn }
            | Op::Abort { txn } => *txn,
            Op::Gc
            | Op::Pump { .. }
            | Op::Compact
            | Op::RebuildIndex
            | Op::AlterItems { .. }
            | Op::CreateOrdered { .. }
            | Op::DropOrdered { .. }
            | Op::DropItemsProjection
            | Op::CreateFacet
            | Op::DropFacet => {
                return None;
            }
        })
    }
}

/// Outcome of one [`Op`].
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq)]
pub enum OpResult {
    /// `Begin` succeeded.
    Begun { snapshot: Snapshot },
    /// `Insert` succeeded.
    Inserted(RowId),
    /// `Update` or `Delete` succeeded.
    Done,
    /// `Update` or `Delete` of a key the transaction cannot see.
    KeyNotVisible,
    /// A write failed (for example `DuplicateKey`).
    Failed(Error),
    /// `GetByPk` result.
    Row(Option<(RowId, Row)>),
    /// `Scan` result in `RowId` order, or `ScanRange` result in key order.
    Rows(Vec<(RowId, Row)>),
    /// `Commit` succeeded; `None` for a read-only commit.
    Committed(Option<Timestamp>),
    /// `Commit` failed.
    CommitFailed(Error),
    /// `Abort` done.
    Aborted,
    /// `Gc`, `Pump`, `Compact` or `RebuildIndex` done.
    Collected,
    /// Phase 16: `AlterItems` committed.
    Altered,
    /// `ScanProjection` result: projected rows in `RowId` order.
    Projected(Vec<(RowId, Vec<Value>)>),
    /// `Facets` result: count per category, in value order, no zeros.
    Facets(Vec<(Value, usize)>),
    /// Phase 23: `IndexRead` entries: the tuple and the `RowId`, in index order.
    Entries(Vec<(Vec<Value>, RowId)>),
    /// Phase 24: `FacetCounts` result: `matched` and the counts per counted position.
    FacetCounts {
        matched: usize,
        columns: Vec<Vec<(Value, usize)>>,
    },
    /// `Query` result of an engine.
    Query(Result<ResultSet, Error>),
    /// `Query` result of the reference evaluator, with tolerances.
    Expected(Result<Expected, Error>),
}

/// Whether an engine result matches the expected one: [`crate::query::matches`] for queries, equality
/// otherwise.
pub fn result_matches(expected: &OpResult, actual: &OpResult) -> Result<(), String> {
    match (expected, actual) {
        (OpResult::Expected(Ok(e)), OpResult::Query(Ok(a))) => matches(e, a),
        (OpResult::Expected(Err(e)), OpResult::Query(Err(a))) if e == a => Ok(()),
        (e, a) if e == a => Ok(()),
        (e, a) => Err(format!("expected {e:?}, got {a:?}")),
    }
}

/// Name of the table every history runs against.
pub const ITEMS: &str = "items";

/// `items(id Int64 PK, category Text NOT NULL, value Float64 NULL, payload Json NULL)`.
pub fn items_table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: ITEMS.to_owned(),
        columns: vec![
            col("id", DataType::Int64, false),
            col("category", DataType::Text, false),
            col("value", DataType::Float64, true),
            col("payload", DataType::Json, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

/// Phase 22: name of the `lines` table.
pub const LINES: &str = "lines";

/// Phase 22: `lines(order_id Int64, line Int64, sku Text, qty Int64, price Decimal(12, 2),
/// day Date, at Timestamp NULL, placed Timestamp)` keyed `(order_id, line)` (Phase 24b:
/// `placed`, NOT NULL, so it can be banded; review round 1 L4).
///
/// # Panics
///
/// Never (`Decimal(12, 2)` is a valid type).
pub fn lines_table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: LINES.to_owned(),
        columns: vec![
            col("order_id", DataType::Int64, false),
            col("line", DataType::Int64, false),
            col("sku", DataType::Text, false),
            col("qty", DataType::Int64, false),
            col("price", DataType::decimal(12, 2).unwrap(), false),
            col("day", DataType::Date, false),
            col("at", DataType::Timestamp, true),
            col("placed", DataType::Timestamp, false),
        ],
        primary_key: vec![ColumnId::ZERO, ColumnId::new(1)],
    }
}

/// Phase 22 (code review of item 10, M1): name of the `codes` table.
pub const CODES: &str = "codes";

/// Phase 22: `codes(code Text, day Date, n Int64 NULL)` keyed `(code, day)`: a composite key
/// of a `Text` and a `Date` component.
pub fn codes_table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: CODES.to_owned(),
        columns: vec![
            col("code", DataType::Text, false),
            col("day", DataType::Date, false),
            col("n", DataType::Int64, true),
        ],
        primary_key: vec![ColumnId::ZERO, ColumnId::new(1)],
    }
}

/// Phase 22: a bound on a `codes` key prefix (one or two components).
fn gen_code_bound(rng: &mut ChaCha8Rng) -> CodeBound {
    let p = (
        rng.random_range(0..8),
        rng.random_bool(0.5).then(|| rng.random_range(0..5)),
    );
    match rng.random_range(0..100) {
        0..15 => Bound::Unbounded,
        15..55 => Bound::Included(p),
        _ => Bound::Excluded(p),
    }
}

/// Phase 22: a `codes` op (writes only in a writing transaction; inserts only in insert-only
/// histories).
fn gen_codes_op(rng: &mut ChaCha8Rng, cfg: &HistoryConfig, txn: u32, write: bool) -> Op {
    let (code, day) = (rng.random_range(0..8), rng.random_range(0..5));
    let r = rng.random_range(0..100);
    match r {
        0..35 if write => Op::CodeInsert {
            txn,
            code,
            day,
            n: rng.random_bool(0.8).then(|| rng.random_range(-5..5)),
        },
        35..45 if write && !cfg.insert_only => Op::CodeDelete { txn, code, day },
        45..60 if write && !cfg.insert_only => Op::UpdateColumns {
            txn,
            target: PatchTarget::Codes { code, day },
            slots: vec![(
                2,
                if rng.random_bool(0.2) {
                    Value::Null
                } else {
                    Value::Int64(rng.random_range(-5..5))
                },
            )],
        },
        _ if r % 3 == 0 => Op::CodeGet { txn, code, day },
        _ if r % 3 == 1 => Op::CodeScanPrefix { txn, code },
        _ => Op::CodeScanRange {
            txn,
            lower: gen_code_bound(rng),
            upper: gen_code_bound(rng),
        },
    }
}

/// Phase 22: a `lines` row's values.
fn gen_line_spec(rng: &mut ChaCha8Rng) -> LineSpec {
    LineSpec {
        sku: rng.random_range(0..5),
        qty: rng.random_range(-3..20),
        cents: rng.random_range(-2_000..20_000),
        day: rng.random_range(-3..12),
        at: rng
            .random_bool(0.8)
            .then(|| rng.random_range(-5..100) * 1_000_000),
        placed: rng.random_range(-5..100) * 1_000_000,
    }
}

/// Phase 22: the slots of a `lines` patch (a non-empty subset of the non-key slots, in random
/// order), with values of a fresh row; or, rarely, a patch the engine refuses.
fn gen_line_patch(rng: &mut ChaCha8Rng) -> Vec<(u16, Value)> {
    // A few refused patches: a key slot, a value of another type, NULL in a non-nullable
    // slot, a slot beyond the table, a repeated slot, no slot.
    if rng.random_bool(0.06) {
        return match rng.random_range(0..6) {
            0 => vec![(3, Value::Int64(1)), (1, Value::Int64(9))],
            1 => vec![(4, Value::text("x"))],
            2 => vec![(2, Value::Null)],
            3 => vec![(8, Value::Int64(1))],
            4 => vec![(3, Value::Int64(1)), (3, Value::Int64(2))],
            _ => Vec::new(),
        };
    }
    let row = gen_line_spec(rng).to_row(0, 0);
    let mut slots: Vec<u16> = (2..8).filter(|_| rng.random_bool(0.4)).collect();
    if slots.is_empty() {
        slots.push(rng.random_range(2..8));
    }
    if rng.random_bool(0.5) {
        slots.reverse();
    }
    slots
        .into_iter()
        .map(|c| (c, row.values()[usize::from(c)].clone()))
        .collect()
}

/// Phase 22: the slots of an `items` patch (`category`, `value`, or both).
fn gen_items_patch(rng: &mut ChaCha8Rng, spread: i32) -> Vec<(u16, Value)> {
    let spec = gen_row(rng, spread);
    let category = (1, Value::Text(spec.category.clone()));
    let value = (2, spec.value.map_or(Value::Null, Value::float));
    match rng.random_range(0..3) {
        0 => vec![category],
        1 => vec![value],
        _ => vec![value, category],
    }
}

/// Phase 22: bounds on `lines` key prefixes of one or two components (values in `-3..5`).
fn gen_lines_bounds(rng: &mut ChaCha8Rng) -> (Bound<Vec<i64>>, Bound<Vec<i64>>) {
    let side = |rng: &mut ChaCha8Rng| {
        let n = rng.random_range(1..=2);
        let p: Vec<i64> = (0..n).map(|_| rng.random_range(-3..5)).collect();
        match rng.random_range(0..100) {
            0..15 => Bound::Unbounded,
            15..60 => Bound::Included(p),
            _ => Bound::Excluded(p),
        }
    };
    (side(rng), side(rng))
}

/// Phase 22: a query on `lines`: filters on the leading key column (pushed down), the new
/// types and `qty`; plain or `GROUP BY day` with `SUM`/`AVG`/`MIN`/`MAX` of the new types.
pub fn gen_lines_query(rng: &mut ChaCha8Rng) -> Query {
    let mut q = Query::table(LINES);
    let cmp = |rng: &mut ChaCha8Rng, a: Expr, b: Expr| match rng.random_range(0..6) {
        0 => a.eq(b),
        1 => a.ne(b),
        2 => a.lt(b),
        3 => a.le(b),
        4 => a.gt(b),
        _ => a.ge(b),
    };
    for _ in 0..rng.random_range(0..=2) {
        let e = match rng.random_range(0..5) {
            0 => {
                let v = rng.random_range(-3..5_i64);
                cmp(rng, col("order_id"), lit(v))
            }
            1 => {
                let v = Value::decimal(rng.random_range(-2_000..20_000), 2).unwrap();
                cmp(rng, col("price"), lit(v))
            }
            2 => {
                let v = Value::date_days(rng.random_range(-3..12)).unwrap();
                cmp(rng, col("day"), lit(v))
            }
            3 => {
                let v = Value::timestamp_micros(rng.random_range(-5..100) * 1_000_000).unwrap();
                cmp(rng, col("at"), lit(v))
            }
            _ => {
                let v = rng.random_range(-3..20_i64);
                cmp(rng, col("qty"), lit(v)).or(col("at").is_null())
            }
        };
        q = q.filter(e);
    }
    if rng.random_bool(0.5) {
        q = q
            .group_by(["day"])
            .agg(count_star())
            .agg(sum("price"))
            .agg(min("at"))
            .agg(max("at"))
            .agg(max("price"));
        if rng.random_bool(0.3) {
            q = q.agg(avg("price"));
        }
        if rng.random_bool(0.5) {
            q = q.order_by("day", Order::Desc);
        }
    } else {
        q = q.select(["order_id", "line", "price", "day", "at"]);
        if rng.random_bool(0.5) {
            q = q
                .order_by("price", Order::Asc)
                .order_by("order_id", Order::Asc)
                .order_by("line", Order::Asc);
        }
    }
    q
}

/// Phase 22: a `lines` or `codes` op of a writing transaction, or an `items` patch (in an
/// insert-only history only inserts and reads: code review of item 10, L3).
fn gen_lines_write(rng: &mut ChaCha8Rng, cfg: &HistoryConfig, txn: u32) -> Op {
    if rng.random_bool(0.35) {
        return gen_codes_op(rng, cfg, txn, true);
    }
    let (order, line) = (rng.random_range(-2..4), rng.random_range(-2..4));
    match rng.random_range(0..100) {
        30..85 if cfg.insert_only => gen_lines_read(rng, cfg, txn),
        0..30 => Op::LineInsert {
            txn,
            order,
            line,
            spec: gen_line_spec(rng),
        },
        30..42 => Op::LineUpdate {
            txn,
            order,
            line,
            spec: gen_line_spec(rng),
        },
        42..52 => Op::LineDelete { txn, order, line },
        52..72 => Op::UpdateColumns {
            txn,
            target: PatchTarget::Lines { order, line },
            slots: gen_line_patch(rng),
        },
        // `items` patches only in histories without schema changes (a dropped slot's patch
        // is refused; its rule is tested in `nexdb-txn` `patch.rs`).
        72..85 if cfg.ddl_ratio == 0.0 => Op::UpdateColumns {
            txn,
            target: PatchTarget::Items {
                key: rng.random_range(0..cfg.key_space),
            },
            slots: gen_items_patch(rng, value_spread(cfg)),
        },
        72..85 => Op::UpdateColumns {
            txn,
            target: PatchTarget::Lines { order, line },
            slots: gen_line_patch(rng),
        },
        _ => gen_lines_read(rng, cfg, txn),
    }
}

/// Phase 22: a `lines` or `codes` read.
fn gen_lines_read(rng: &mut ChaCha8Rng, cfg: &HistoryConfig, txn: u32) -> Op {
    if rng.random_bool(0.3) {
        return gen_codes_op(rng, cfg, txn, false);
    }
    match rng.random_range(0..100) {
        0..30 => Op::LineGet {
            txn,
            order: rng.random_range(-3..5),
            line: rng.random_range(-3..5),
        },
        30..50 => Op::ScanPrefix {
            txn,
            order: rng.random_range(-3..5),
        },
        50..75 => {
            let (lower, upper) = gen_lines_bounds(rng);
            Op::LinesScanRange { txn, lower, upper }
        }
        _ if cfg.query_ratio > 0.0 => Op::Query {
            txn,
            query: Box::new(
                if cfg.ordered_ratio > 0.0 && rng.random_bool(cfg.ordered_ratio) {
                    gen_ordered_query(rng, false)
                } else {
                    gen_lines_query(rng)
                },
            ),
        },
        _ => Op::ScanPrefix {
            txn,
            order: rng.random_range(-2..4),
        },
    }
}

/// The categories rows are generated with.
pub const CATEGORIES: [&str; 6] = ["books", "toys", "café", "日本", "ünïcödé", "α β"];
const SPECIAL_FLOATS: [f64; 5] = [f64::NAN, -0.0, 0.0, f64::INFINITY, f64::NEG_INFINITY];

/// The `spread` of generated `items.value`s ([`gen_row`]): 0 without queries and ordered
/// indexes; with ordered indexes (Phase 23 item 10) a narrow one, so unique `items(value)`
/// tuples collide (`UniqueViolation`, index-key conflicts, failed unique builds).
fn value_spread(cfg: &HistoryConfig) -> i32 {
    if cfg.ordered_ratio > 0.0 {
        8
    } else if cfg.query_ratio > 0.0 {
        1000
    } else {
        0
    }
}

/// A row; with a positive `spread` most values are small integers in `-spread..spread`, so
/// float sums over them are exact in any order (Phase 6 spec, "History changes"). No extra
/// draw with 0.
fn gen_row(rng: &mut ChaCha8Rng, spread: i32) -> RowSpec {
    let category = Arc::from(CATEGORIES[rng.random_range(0..CATEGORIES.len())]);
    let value = match rng.random_range(0..10) {
        0 => None,
        1 => Some(SPECIAL_FLOATS[rng.random_range(0..SPECIAL_FLOATS.len())]),
        _ if spread > 0 && rng.random_bool(0.875) => {
            Some(f64::from(rng.random_range(-spread..spread)))
        }
        _ => Some(random_finite(rng)),
    };
    let payload = if rng.random_bool(0.3) {
        None
    } else {
        Some(gen_json(rng))
    };
    RowSpec {
        category,
        value,
        payload,
    }
}

/// A finite `f64` from random bits, so magnitudes and subnormals of every size occur.
fn random_finite(rng: &mut ChaCha8Rng) -> f64 {
    loop {
        let v = f64::from_bits(rng.random());
        if v.is_finite() {
            return v;
        }
    }
}

/// A small JSON object with up to 3 keys in random order and random whitespace.
fn gen_json(rng: &mut ChaCha8Rng) -> String {
    let mut keys = ["a", "b", "c"];
    let n = rng.random_range(0..=3);
    for i in 0..keys.len() {
        let j = rng.random_range(i..keys.len());
        keys.swap(i, j);
    }
    let ws = |rng: &mut ChaCha8Rng| [" ", "", "\n"][rng.random_range(0..3)];
    let mut out = String::from("{");
    for (i, key) in keys[..n].iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let value = match rng.random_range(0..3) {
            0 => rng.random_range(-100..100).to_string(),
            1 => format!("\"s{}\"", rng.random_range(0..10)),
            _ => rng.random_bool(0.5).to_string(),
        };
        out.push_str(&format!("{}\"{key}\":{}{value}", ws(rng), ws(rng)));
    }
    out.push('}');
    out
}

/// The columns [`Op::GetMany`] projects to: `id` and `category` (never dropped: the history's
/// index uses `category`).
pub const ITEMS_ID_CATEGORY: [nexdb_core::ColumnId; 2] =
    [nexdb_core::ColumnId::ZERO, nexdb_core::ColumnId::new(1)];

/// A `Scan`, or one of the other read ops by their ratios (no draw when a ratio is 0).
/// Phase 23: a non-NULL value of column `pos` of `slot`'s index, from the domain its table's
/// rows draw.
fn gen_slot_value(rng: &mut ChaCha8Rng, cfg: &HistoryConfig, slot: u8, pos: usize) -> Value {
    match (slot, pos) {
        (0, 0) | (1, 1) => loop {
            if let Some(v) = gen_row(rng, value_spread(cfg)).value {
                break Value::float(v);
            }
        },
        (1, 0) => Value::text(CATEGORIES[rng.random_range(0..CATEGORIES.len())]),
        (2, 0) => Value::date_days(rng.random_range(-3..12)).unwrap(),
        (2, 1) => Value::text(SKUS[rng.random_range(0..SKUS.len())]),
        (3, 0) => Value::Int64(rng.random_range(-5..5)),
        _ => unreachable!("slot columns"),
    }
}

/// Phase 23: an ordered-index read of `slot`: a unique slot's point read, or a range of an
/// equality prefix and bounds on the next column, entries or rows, with or without a limit.
fn gen_index_read(rng: &mut ChaCha8Rng, cfg: &HistoryConfig, txn: u32, slot: u8) -> Op {
    let (_, columns, unique) = ordered_slot(slot);
    let k = columns.len();
    if unique && rng.random_bool(0.3) {
        let tuple = (0..k).map(|p| gen_slot_value(rng, cfg, slot, p)).collect();
        return Op::GetByUnique { txn, slot, tuple };
    }
    let m = rng.random_range(0..=k);
    // Review of items 12–13: a NULL in `eq` or a bound now and then (`NullViolation`).
    let null = |rng: &mut ChaCha8Rng| rng.random_bool(0.03);
    let eq: Vec<Value> = (0..m)
        .map(|p| {
            if null(rng) {
                Value::Null
            } else {
                gen_slot_value(rng, cfg, slot, p)
            }
        })
        .collect();
    let bound = |rng: &mut ChaCha8Rng| {
        if m == k {
            return Bound::Unbounded;
        }
        let v = if null(rng) {
            Value::Null
        } else {
            gen_slot_value(rng, cfg, slot, m)
        };
        match rng.random_range(0..3) {
            0 => Bound::Unbounded,
            1 => Bound::Included(v),
            _ => Bound::Excluded(v),
        }
    };
    let lower = bound(rng);
    let upper = bound(rng);
    Op::IndexRead {
        txn,
        slot,
        eq,
        lower,
        upper,
        limit: rng.random_bool(0.4).then(|| rng.random_range(0..6)),
        rows: rng.random_bool(0.5),
    }
}

/// Phase 24 (item 7): a facet op on `items` or (with `lines_ratio`) `lines`: values from the
/// generated domains plus one no row holds; 0–2 filters, selections on distinct positions,
/// some counted positions, at least one index involved.
///
/// Phase 24b: while the generator's `lines` facet index is live (`facet` is `Some(true)`),
/// half of the `lines` ops address its positions, with band numbers `0..=len` at its banded
/// ones; after its drop (`Some(false)`), a tenth (every target answers `NotCovered`).
fn gen_facet_op(rng: &mut ChaCha8Rng, cfg: &HistoryConfig, txn: u32, facet: Option<bool>) -> Op {
    let table = if cfg.lines_ratio > 0.0 && rng.random_bool(0.6) {
        let share = match facet {
            Some(true) => 0.5,
            Some(false) => 0.1,
            None => 0.0,
        };
        if share > 0.0 && rng.random_bool(share) {
            FacetTable::LinesFacet
        } else {
            FacetTable::Lines
        }
    } else {
        FacetTable::Items
    };
    let positions = u8::try_from(table.columns().len()).expect("few");
    let value = |rng: &mut ChaCha8Rng, p: u8| match (table, p) {
        (FacetTable::Items, _) => match rng.random_range(0..=CATEGORIES.len()) {
            i if i < CATEGORIES.len() => Value::text(CATEGORIES[i]),
            _ => Value::text("none"),
        },
        (FacetTable::Lines | FacetTable::LinesFacet, 0) => match rng.random_range(0..=SKUS.len()) {
            i if i < SKUS.len() => Value::text(SKUS[i]),
            _ => Value::text("none"),
        },
        (FacetTable::LinesFacet, p) => {
            let len = facet_bounds(p).expect("a banded position").len();
            Value::Int64(rng.random_range(0..=i64::try_from(len).expect("few")))
        }
        _ => Value::date_days(rng.random_range(-4..13)).expect("a date"),
    };
    let cond = |rng: &mut ChaCha8Rng, p: u8| -> FacetCond {
        (
            p,
            (0..rng.random_range(1..=3))
                .map(|_| value(rng, p))
                .collect(),
        )
    };
    let mut conds = Vec::new();
    for _ in 0..rng.random_range(0..=2) {
        let p = rng.random_range(0..positions);
        conds.push(cond(rng, p));
    }
    if rng.random_bool(0.3) {
        return Op::BitmapQuery {
            txn,
            table,
            conds: if conds.is_empty() {
                vec![cond(rng, 0)]
            } else {
                conds
            },
        };
    }
    let mut selections = Vec::new();
    for p in 0..positions {
        if rng.random_bool(0.5) {
            selections.push(cond(rng, p));
        }
    }
    let mut counts: Vec<u8> = (0..positions).filter(|_| rng.random_bool(0.6)).collect();
    if conds.is_empty() && selections.is_empty() && counts.is_empty() {
        counts.push(rng.random_range(0..positions));
    }
    Op::FacetCounts {
        txn,
        table,
        filters: conds,
        selections,
        counts,
    }
}

fn scan_op(rng: &mut ChaCha8Rng, cfg: &HistoryConfig, txn: u32, facet: Option<bool>) -> Op {
    if cfg.facet_ratio > 0.0 && rng.random_bool(cfg.facet_ratio) {
        return gen_facet_op(rng, cfg, txn, facet);
    }
    if cfg.get_many_ratio > 0.0 && rng.random_bool(cfg.get_many_ratio) {
        return Op::GetMany {
            txn,
            step: rng.random_range(1..=3),
            columns: rng.random_bool(0.5),
        };
    }
    if cfg.query_ratio > 0.0 && rng.random_bool(cfg.query_ratio) {
        return Op::Query {
            txn,
            query: Box::new(
                if cfg.ordered_ratio > 0.0 && rng.random_bool(cfg.ordered_ratio) {
                    gen_ordered_query(rng, true)
                } else {
                    gen_query(rng)
                },
            ),
        };
    }
    if cfg.index_ratio > 0.0 && rng.random_bool(cfg.index_ratio) {
        return if rng.random_bool(0.6) {
            let category = u8::try_from(rng.random_range(0..CATEGORIES.len())).unwrap();
            Op::IndexLookup { txn, category }
        } else {
            Op::Facets { txn }
        };
    }
    if cfg.projection_ratio > 0.0 && rng.random_bool(cfg.projection_ratio) {
        let filter = rng.random_bool(0.5).then(|| {
            let bound = |rng: &mut ChaCha8Rng| match gen_row(rng, value_spread(cfg)).value {
                None => Bound::Unbounded,
                Some(v) if rng.random_bool(0.5) => Bound::Included(v),
                Some(v) => Bound::Excluded(v),
            };
            (bound(rng), bound(rng))
        });
        return Op::ScanProjection { txn, filter };
    }
    if cfg.range_ratio > 0.0 && rng.random_bool(cfg.range_ratio) {
        let (lower, upper) = gen_range(rng, cfg.key_space);
        Op::ScanRange { txn, lower, upper }
    } else {
        Op::Scan { txn }
    }
}

/// A value for query predicates: mostly small integers, sometimes special or NULL.
fn gen_query_value(rng: &mut ChaCha8Rng) -> Value {
    match rng.random_range(0..20) {
        0 => Value::Null,
        1..=2 => Value::float(SPECIAL_FLOATS[rng.random_range(0..SPECIAL_FLOATS.len())]),
        _ => Value::float(f64::from(rng.random_range(-1000..1000))),
    }
}

/// One predicate on `items` (recursive through `NOT` and `OR`, depth-limited).
fn gen_predicate(rng: &mut ChaCha8Rng, depth: u32) -> Expr {
    let cmp = |rng: &mut ChaCha8Rng, a: Expr, b: Expr| match rng.random_range(0..6) {
        0 => a.eq(b),
        1 => a.ne(b),
        2 => a.lt(b),
        3 => a.le(b),
        4 => a.gt(b),
        _ => a.ge(b),
    };
    match rng.random_range(0..if depth == 0 { 6 } else { 4 }) {
        0 => {
            let v = gen_query_value(rng);
            if rng.random_bool(0.2) {
                cmp(rng, lit(v), col("value"))
            } else {
                cmp(rng, col("value"), lit(v))
            }
        }
        1 => col("id").eq(lit(rng.random_range(-1..17_i64))),
        2 => {
            let k = rng.random_range(-1..17_i64);
            let other = rng.random_range(-1..17_i64);
            cmp(rng, col("id"), lit(k)).and(cmp(rng, col("id"), lit(other)))
        }
        3 => {
            let c = CATEGORIES[rng.random_range(0..CATEGORIES.len())];
            match rng.random_range(0..4) {
                0 => col("value").is_null(),
                1 => col("category").ne(lit(c)),
                // Text ranges, also on the indexed column (never index-narrowed).
                2 => cmp(rng, col("category"), lit(c)),
                // IS NULL of a comparison: NULL exactly where `value` is NULL.
                _ => {
                    let v = gen_query_value(rng);
                    cmp(rng, col("value"), lit(v)).is_null()
                }
            }
        }
        4 => !gen_predicate(rng, depth + 1),
        _ => gen_predicate(rng, depth + 1).or(gen_predicate(rng, depth + 1)),
    }
}

/// Phase 23 item 10: a query shaped for the ordered-index rule (`ordered_slot`): on `items`
/// an equality on `category` and/or bounds on `value`, ordered by `value` (and maybe `id`),
/// with a limit; on `lines` an equality on `day`, ordered by `sku`, with a limit. Ties at the
/// cut are common (narrow values, `value_spread`).
fn gen_ordered_query(rng: &mut ChaCha8Rng, items: bool) -> Query {
    let dir = |rng: &mut ChaCha8Rng| {
        if rng.random_bool(0.5) {
            Order::Asc
        } else {
            Order::Desc
        }
    };
    let limit = rng.random_range(0..6usize);
    if !items {
        let day = Value::date_days(rng.random_range(-3..12)).unwrap();
        let d = dir(rng);
        return Query::table(LINES)
            .filter(col("day").eq(lit(day)))
            .select(["order_id", "line", "sku", "day"])
            .order_by("sku", d)
            .limit(limit);
    }
    let mut q = Query::table(ITEMS).select(["id", "category", "value"]);
    let category = rng.random_bool(0.6);
    if category {
        let c = CATEGORIES[rng.random_range(0..CATEGORIES.len())];
        q = q.filter(col("category").eq(lit(c)));
    }
    if !category || rng.random_bool(0.3) {
        // Review of items 10–11 (L-b): NaN, −0.0 and ±∞ literals, and `Float64` equality
        // conjuncts (the index's equality and order are not SQL's: the residual filter decides).
        let v = if rng.random_bool(0.25) {
            SPECIAL_FLOATS[rng.random_range(0..SPECIAL_FLOATS.len())]
        } else {
            f64::from(rng.random_range(-8..8))
        };
        q = q.filter(match rng.random_range(0..6) {
            0 => col("value").gt(lit(v)),
            1 => col("value").ge(lit(v)),
            2 => col("value").lt(lit(v)),
            3 => col("value").le(lit(v)),
            _ => col("value").eq(lit(v)),
        });
    }
    let d = dir(rng);
    q = q.order_by("value", d);
    if rng.random_bool(0.3) {
        q = q.order_by("id", dir(rng));
    }
    q.limit(limit)
}

/// A generated query on `items` (Phase 6 spec, "History changes").
pub fn gen_query(rng: &mut ChaCha8Rng) -> Query {
    let mut q = Query::table(ITEMS);
    if rng.random_bool(0.5) {
        let c = CATEGORIES[rng.random_range(0..CATEGORIES.len())];
        q = q.filter(col("category").eq(lit(c)));
    }
    if rng.random_bool(0.7) {
        q = q.filter(gen_predicate(rng, 0));
    }
    if rng.random_bool(0.05) {
        q = q.filter(col("id").eq(lit(Value::Null)).or(lit(true)));
    }
    let limit = rng.random_bool(0.3).then(|| rng.random_range(0..5usize));
    // Output columns that may be sorted on (never float SUM/AVG: their order is tolerant).
    let mut sortable: Vec<String> = Vec::new();
    if rng.random_bool(0.5) {
        let mut select: Vec<&str> = ["id", "category", "value"]
            .into_iter()
            .filter(|_| rng.random_bool(0.6))
            .collect();
        if rng.random_bool(0.1) {
            select.push("payload");
        }
        if select.is_empty() {
            select.push("id");
        }
        sortable.extend(
            select
                .iter()
                .filter(|c| **c != "payload")
                .map(|c| (*c).to_owned()),
        );
        q = q.select(select);
    } else {
        let groups: &[&str] = match rng.random_range(0..4) {
            0 => &[],
            1 => &["category"],
            2 => &["value"],
            _ => &["category", "value"],
        };
        q = q.group_by(groups.iter().copied());
        sortable.extend(groups.iter().map(|c| (*c).to_owned()));
        let mut aggs: Vec<(Agg, bool)> = Vec::new();
        let push = |agg: Agg, sortable: bool, aggs: &mut Vec<(Agg, bool)>| {
            if !aggs.iter().any(|(a, _)| *a == agg) {
                aggs.push((agg, sortable));
            }
        };
        if rng.random_bool(0.7) {
            push(count_star(), true, &mut aggs);
        }
        if rng.random_bool(0.5) {
            push(sum("value"), false, &mut aggs);
            push(count("value"), true, &mut aggs);
        }
        if rng.random_bool(0.3) {
            push(avg("value"), false, &mut aggs);
            push(count("value"), true, &mut aggs);
        }
        for (agg, p) in [
            (min("value"), 0.3),
            (max("value"), 0.3),
            (sum("id"), 0.3),
            (avg("id"), 0.2),
            (min("id"), 0.2),
            (max("id"), 0.2),
        ] {
            if rng.random_bool(p) {
                push(agg, true, &mut aggs);
            }
        }
        if aggs.is_empty() && groups.is_empty() {
            push(count_star(), true, &mut aggs);
        }
        for (agg, s) in aggs {
            if s {
                let name = match &agg.column {
                    None => "count(*)".to_owned(),
                    Some(c) => format!("{}({c})", agg_name(&agg)),
                };
                sortable.push(name);
            }
            q = q.agg(agg);
        }
    }
    if !sortable.is_empty() && rng.random_bool(0.4) {
        for _ in 0..rng.random_range(1..=2) {
            let key = sortable[rng.random_range(0..sortable.len())].clone();
            if q.order_by.iter().all(|(k, _)| *k != key) {
                let order = if rng.random_bool(0.5) {
                    Order::Asc
                } else {
                    Order::Desc
                };
                q = q.order_by(&key, order);
            }
        }
    }
    if let Some(n) = limit {
        q = q.limit(n);
    }
    q
}

fn agg_name(agg: &Agg) -> &'static str {
    use nexdb_core::query::AggFunc;
    match agg.func {
        AggFunc::Count => "count",
        AggFunc::Sum => "sum",
        AggFunc::Min => "min",
        AggFunc::Max => "max",
        AggFunc::Avg => "avg",
    }
}

/// Range bounds: each side Unbounded 15 %, Included 45 %, Excluded 40 %, values in
/// `-1..=key_space`; about 10 % single-key and 10 % empty among bounded pairs.
pub fn gen_range(rng: &mut ChaCha8Rng, key_space: i64) -> (Bound<i64>, Bound<i64>) {
    let mut a = rng.random_range(-1..=key_space);
    let mut b = rng.random_range(-1..=key_space);
    let shape = rng.random_range(0..100);
    if shape < 10 {
        return (Bound::Included(a), Bound::Included(a));
    }
    if (a > b) != (shape < 20) {
        std::mem::swap(&mut a, &mut b); // ascending, except ~10 % deliberately descending
    }
    let side = |rng: &mut ChaCha8Rng, v: i64| match rng.random_range(0..100) {
        0..15 => Bound::Unbounded,
        15..60 => Bound::Included(v),
        _ => Bound::Excluded(v),
    };
    (side(rng, a), side(rng, b))
}

/// The `KeyRange` of value bounds on the one-column key of `def` (tests and the bench).
///
/// # Panics
///
/// Panics unless `def` has a one-column key (on a composite key a full-length bound would be
/// a prefix bound: an included upper bound would also take every key extending it), or for
/// bounds its key column does not admit.
pub fn value_range(def: &TableDef, lower: Bound<Value>, upper: Bound<Value>) -> KeyRange {
    assert_eq!(
        def.primary_key.len(),
        1,
        "value_range needs a one-column key"
    );
    KeyRange::from_values(
        def,
        lower.as_ref().map(std::slice::from_ref),
        upper.as_ref().map(std::slice::from_ref),
    )
    .expect("bounds of the key column's type")
}

/// The `KeyRange` of an `i64` key range (the `items` table's one-column `Int64` key).
///
/// # Panics
///
/// Never: `Int64` bounds of one component are always a valid range.
pub fn key_range(lower: Bound<i64>, upper: Bound<i64>) -> KeyRange {
    let (lower, upper) = (
        lower.map(|v| [Value::Int64(v)]),
        upper.map(|v| [Value::Int64(v)]),
    );
    KeyRange::from_typed_values(
        &[DataType::Int64],
        lower.as_ref().map(|v| &v[..]),
        upper.as_ref().map(|v| &v[..]),
    )
    .expect("Int64 bounds")
}

struct OpenTxn {
    txn: u32,
    read_only: bool,
    remaining: usize,
}

/// Generates a history from `seed`.
pub fn generate(seed: u64, cfg: &HistoryConfig) -> Vec<Op> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut ops = Vec::new();
    let mut open: Vec<OpenTxn> = Vec::new();
    let mut begun = 0usize;
    // Phase 16: the generator's view of `items`' columns beyond the creation's four: (name,
    // live) per added slot, whether `payload` is live, and a name counter.
    let mut schema = GenSchema::default();
    // Phase 23: the generator's view of the ordered-index slots (a failed unique build is
    // still "live" here: its reads and drop answer the same on every target).
    let mut live = [false; 4];
    let mut projection_dropped = false;
    let slots = if cfg.lines_ratio > 0.0 { 4 } else { 2 };
    // Phase 24b: the generator's view of the `lines` facet index (ops address it only while
    // it is live here; an older snapshot may still predate it or see it dropped).
    let mut facet_live: Option<bool> = None;
    loop {
        if cfg.facet_ratio > 0.0 && cfg.lines_ratio > 0.0 && rng.random_bool(cfg.facet_ratio / 40.0)
        {
            let live = facet_live != Some(true);
            facet_live = Some(live);
            ops.push(if live { Op::CreateFacet } else { Op::DropFacet });
            continue;
        }
        if cfg.ordered_ratio > 0.0 && rng.random_bool(cfg.ordered_ratio / 16.0) {
            if cfg.projection_ratio > 0.0 && !projection_dropped && rng.random_bool(0.1) {
                projection_dropped = true;
                ops.push(Op::DropItemsProjection);
                continue;
            }
            let slot = rng.random_range(0..slots);
            let s = usize::from(slot);
            live[s] = !live[s];
            ops.push(if live[s] {
                Op::CreateOrdered { slot }
            } else {
                Op::DropOrdered { slot }
            });
            continue;
        }
        if cfg.gc_ratio > 0.0 && rng.random_bool(cfg.gc_ratio) {
            ops.push(Op::Gc);
            continue;
        }
        if cfg.ddl_ratio > 0.0 && rng.random_bool(cfg.ddl_ratio) {
            ops.push(Op::AlterItems {
                change: schema.next_change(&mut rng),
            });
            continue;
        }
        if cfg.projection_ratio > 0.0 {
            match rng.random_range(0..100) {
                0..15 => {
                    ops.push(Op::Pump {
                        steps: rng.random_range(1..=3),
                    });
                    continue;
                }
                15..18 => {
                    ops.push(Op::Compact);
                    continue;
                }
                _ => {}
            }
        }
        if cfg.index_ratio > 0.0 {
            match rng.random_range(0..100) {
                0..15 if cfg.projection_ratio == 0.0 => {
                    ops.push(Op::Pump {
                        steps: rng.random_range(1..=3),
                    });
                    continue;
                }
                15 => {
                    ops.push(Op::RebuildIndex);
                    continue;
                }
                _ => {}
            }
        }
        let can_begin = begun < cfg.transactions && open.len() < cfg.max_open;
        if !can_begin && open.is_empty() {
            break;
        }
        if can_begin && (open.is_empty() || rng.random_bool(0.3)) {
            let txn = u32::try_from(begun).unwrap();
            begun += 1;
            open.push(OpenTxn {
                txn,
                read_only: rng.random_bool(cfg.read_only_ratio),
                remaining: rng.random_range(cfg.ops_per_txn.clone()),
            });
            ops.push(Op::Begin { txn });
            continue;
        }
        let i = rng.random_range(0..open.len());
        let t = &mut open[i];
        let txn = t.txn;
        if t.remaining == 0 {
            open.swap_remove(i);
            let abort = rng.random_bool(cfg.abort_ratio);
            ops.push(if abort {
                Op::Abort { txn }
            } else {
                Op::Commit { txn }
            });
            continue;
        }
        t.remaining -= 1;
        let key = rng.random_range(0..cfg.key_space);
        let read_only = t.read_only;
        if cfg.ordered_ratio > 0.0 && live.iter().any(|l| *l) && rng.random_bool(cfg.ordered_ratio)
        {
            let candidates: Vec<u8> = (0..slots).filter(|s| live[usize::from(*s)]).collect();
            let slot = candidates[rng.random_range(0..candidates.len())];
            ops.push(gen_index_read(&mut rng, cfg, txn, slot));
            continue;
        }
        if cfg.lines_ratio > 0.0 && rng.random_bool(cfg.lines_ratio) {
            ops.push(if read_only {
                gen_lines_read(&mut rng, cfg, txn)
            } else {
                gen_lines_write(&mut rng, cfg, txn)
            });
            continue;
        }
        let op = if t.read_only {
            if rng.random_range(0..100) < 70 {
                Op::GetByPk { txn, key }
            } else {
                scan_op(&mut rng, cfg, txn, facet_live)
            }
        } else {
            match rng.random_range(0..100) {
                0..30 => Op::Insert {
                    txn,
                    key,
                    row: gen_row(&mut rng, value_spread(cfg)),
                },
                30..70 if cfg.insert_only => Op::Insert {
                    txn,
                    key,
                    row: gen_row(&mut rng, value_spread(cfg)),
                },
                30..55 => Op::Update {
                    txn,
                    key,
                    row: gen_row(&mut rng, value_spread(cfg)),
                },
                55..70 => Op::Delete { txn, key },
                70..90 => Op::GetByPk { txn, key },
                _ => scan_op(&mut rng, cfg, txn, facet_live),
            }
        };
        ops.push(op);
    }
    ops
}

/// Something a history can run against: the model, or (in later phases) the engine.
///
/// Every method has the semantics of the Phase 0 model (`docs/specs/phase-0-foundations.md`).
pub trait HistoryTarget {
    /// An open transaction.
    type Txn;
    /// Creates a table (auto-commit DDL).
    fn create_table(&mut self, def: TableDefInput) -> Result<(TableId, Timestamp), Error>;
    /// Begins a transaction.
    fn begin(&mut self) -> Self::Txn;
    /// Begins a transaction that only reads: [`execute`] uses it for every transaction of the
    /// history without `Insert`, `Update` or `Delete` (Phase 10: the engine's
    /// `begin_read_only`). Defaults to [`HistoryTarget::begin`].
    fn begin_read_only(&mut self) -> Self::Txn {
        self.begin()
    }
    /// The transaction's snapshot.
    fn snapshot(&self, txn: &Self::Txn) -> Snapshot;
    /// Inserts a row.
    fn insert(&mut self, txn: &mut Self::Txn, table: TableId, row: Row) -> Result<RowId, Error>;
    /// Updates a row.
    fn update(
        &mut self,
        txn: &mut Self::Txn,
        table: TableId,
        id: RowId,
        row: Row,
    ) -> Result<(), Error>;
    /// Deletes a row.
    fn delete(&mut self, txn: &mut Self::Txn, table: TableId, id: RowId) -> Result<(), Error>;
    /// Phase 22: replaces `columns` of a visible row (`Txn::update_columns`).
    fn update_columns(
        &mut self,
        txn: &mut Self::Txn,
        table: TableId,
        id: RowId,
        columns: &[(ColumnId, Value)],
    ) -> Result<(), Error>;
    /// Reads the row with a primary key.
    fn get_by_pk(
        &self,
        txn: &Self::Txn,
        table: TableId,
        key: &[Value],
    ) -> Result<Option<(RowId, Row)>, Error>;
    /// Reads the whole table.
    fn scan(&self, txn: &Self::Txn, table: TableId) -> Result<Vec<(RowId, Row)>, Error>;
    /// Reads a key range, in key order.
    fn scan_range(
        &self,
        txn: &Self::Txn,
        table: TableId,
        range: &KeyRange,
    ) -> Result<Vec<(RowId, Row)>, Error>;
    /// Phase 22: the rows whose key starts with the values `prefix`, in key order. Default:
    /// [`HistoryTarget::scan_range`] of `KeyRange::prefix` (the engine's encoded range).
    ///
    /// # Panics
    ///
    /// The default: the target has no table definitions.
    fn scan_prefix(
        &self,
        txn: &Self::Txn,
        table: TableId,
        prefix: &[Value],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let def = self
            .table_def(txn, table)
            .expect("a target with definitions");
        self.scan_range(txn, table, &KeyRange::prefix(&def, prefix)?)
    }
    /// Phase 22: the rows whose key lies between bounds on key prefixes (an included lower
    /// prefix admits the keys starting with it, an excluded one only those above all of them;
    /// likewise for the upper bound), in key order. Default: [`HistoryTarget::scan_range`] of
    /// `KeyRange::from_values`.
    ///
    /// # Panics
    ///
    /// The default: the target has no table definitions.
    fn scan_key_bounds(
        &self,
        txn: &Self::Txn,
        table: TableId,
        lower: Bound<&[Value]>,
        upper: Bound<&[Value]>,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let def = self
            .table_def(txn, table)
            .expect("a target with definitions");
        self.scan_range(txn, table, &KeyRange::from_values(&def, lower, upper)?)
    }
    /// Phase 21: the visible rows among `ids` (ascending), in `RowId` order. Default: the
    /// target's scan, filtered (the model).
    fn get_many(
        &self,
        txn: &Self::Txn,
        table: TableId,
        ids: &[RowId],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        Ok(self
            .scan(txn, table)?
            .into_iter()
            .filter(|(id, _)| ids.binary_search(id).is_ok())
            .collect())
    }
    /// Phase 21: [`HistoryTarget::get_many`] projected to `columns` (rows of those values).
    /// Default: the scan, filtered and projected.
    fn get_many_columns(
        &self,
        txn: &Self::Txn,
        table: TableId,
        ids: &[RowId],
        columns: &[nexdb_core::ColumnId],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        Ok(self
            .get_many(txn, table, ids)?
            .into_iter()
            .map(|(id, row)| {
                let values = columns.iter().map(|c| row.values()[c.index()].clone());
                (id, Row::new(values.collect()))
            })
            .collect())
    }
    /// Phase 16: the definition of `table` the transaction reads and writes with (`None`: the
    /// target has no schema changes; rows have the creation's slots).
    fn table_def(&self, _txn: &Self::Txn, _table: TableId) -> Option<nexdb_core::TableDef> {
        None
    }
    /// Phase 16: `ADD`, `RENAME` or `DROP COLUMN` (auto-commit DDL).
    ///
    /// # Panics
    ///
    /// The default: the target has no DDL (histories with `ddl_ratio` 0 never call it).
    fn alter_table(
        &mut self,
        _table: TableId,
        _change: &nexdb_core::SchemaChange,
    ) -> Result<Timestamp, Error> {
        panic!("this history target has no schema changes")
    }
    /// Creates the `items(id, category, value)` projection (DDL).
    fn create_items_projection(&mut self);
    /// Scans that projection, optionally filtered on `value`; rows in `RowId` order.
    fn scan_projection(
        &mut self,
        txn: &Self::Txn,
        filter: Option<&ValueRange>,
    ) -> Result<Vec<(RowId, Vec<Value>)>, Error>;
    /// Creates the index on `items.category` (DDL).
    fn create_items_index(&mut self);
    /// Rows whose category is `category`, in `RowId` order.
    fn index_lookup(
        &mut self,
        txn: &Self::Txn,
        category: &Value,
    ) -> Result<Vec<(RowId, Row)>, Error>;
    /// Row counts per category, in value order, no zeros.
    fn facet_counts(&mut self, txn: &Self::Txn) -> Result<Vec<(Value, usize)>, Error>;
    /// Resets and rebuilds the index.
    fn rebuild_index(&mut self);
    /// Runs a logical query; the model returns [`OpResult::Expected`], engines
    /// [`OpResult::Query`].
    fn query(&mut self, txn: &Self::Txn, query: &Query) -> OpResult;
    /// Runs maintenance steps.
    fn pump(&mut self, steps: u32);
    /// Requests a projection compaction.
    fn compact(&mut self);
    /// Commits.
    fn commit(&mut self, txn: Self::Txn) -> Result<Option<Timestamp>, Error>;
    /// Aborts.
    fn abort(&mut self, txn: Self::Txn);
    /// Garbage-collects old versions; must not change any result.
    fn gc(&mut self);
    /// Phase 23: creates `slot`'s ordered index (`columns` of `table`) and waits until it is
    /// ready. Default: panics (histories without `ordered_ratio`).
    fn create_ordered(
        &mut self,
        slot: u8,
        table: TableId,
        columns: Vec<ColumnId>,
        unique: bool,
    ) -> Result<(), Error> {
        let _ = (slot, table, columns, unique);
        panic!("this history target has no ordered indexes")
    }
    /// Phase 23: drops `slot`'s ordered index.
    fn drop_ordered(&mut self, slot: u8) -> Result<(), Error> {
        let _ = slot;
        panic!("this history target has no ordered indexes")
    }
    /// Phase 23: drops the `items` projection.
    fn drop_items_projection(&mut self) -> Result<(), Error> {
        panic!("this history target has no drops")
    }
    /// Phase 24b: creates the `lines` facet index ([`FacetTable::LinesFacet`]: `sku`, and
    /// `qty`, `price`, `day`, `placed` banded at [`facet_bounds`]) and waits until it is ready.
    /// Default: panics.
    ///
    /// # Errors
    ///
    /// The DDL's errors.
    fn create_facet(&mut self, lines: TableId) -> Result<(), Error> {
        let _ = lines;
        panic!("this history target has no facet index")
    }
    /// Phase 24b: drops the latest `lines` facet index. Default: panics.
    ///
    /// # Errors
    ///
    /// The DDL's errors.
    fn drop_facet(&mut self) -> Result<(), Error> {
        panic!("this history target has no facet index")
    }
    /// Phase 24: creates the bitmap indexes on `lines(sku)` and `lines(day)` (DDL, in this
    /// order). Default: panics (histories without `facet_ratio`).
    fn create_lines_indexes(&mut self, lines: TableId) {
        let _ = lines;
        panic!("this history target has no lines indexes")
    }
    /// Phase 24: the filtered facet counts of [`Op::FacetCounts`] on `table` (`facet`'s
    /// table). Default: panics.
    ///
    /// # Errors
    ///
    /// The target's read errors.
    fn facet_counts_filtered(
        &mut self,
        txn: &Self::Txn,
        table: TableId,
        facet: FacetTable,
        filters: &[FacetCond],
        selections: &[FacetCond],
        counts: &[u8],
    ) -> Result<FacetAnswer, Error> {
        let _ = (txn, table, facet, filters, selections, counts);
        panic!("this history target has no facet counts")
    }
    /// Phase 24: the rows of [`Op::BitmapQuery`] on `table`, in `RowId` order. Default:
    /// panics.
    ///
    /// # Errors
    ///
    /// The target's read errors.
    fn bitmap_query(
        &mut self,
        txn: &Self::Txn,
        table: TableId,
        facet: FacetTable,
        conds: &[FacetCond],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let _ = (txn, table, facet, conds);
        panic!("this history target has no bitmap scans")
    }
    /// Phase 23: the rows of `slot`'s index within `bounds`, in index order, at most `limit`.
    fn index_range(
        &self,
        txn: &Self::Txn,
        slot: u8,
        bounds: &IndexBounds<'_>,
        limit: Option<usize>,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let _ = (txn, slot, bounds, limit);
        panic!("this history target has no ordered indexes")
    }
    /// Phase 23: the entries (tuple, `RowId`) of `slot`'s index within `bounds`.
    fn index_entries(
        &self,
        txn: &Self::Txn,
        slot: u8,
        bounds: &IndexBounds<'_>,
        limit: Option<usize>,
    ) -> Result<Vec<(Vec<Value>, RowId)>, Error> {
        let _ = (txn, slot, bounds, limit);
        panic!("this history target has no ordered indexes")
    }
    /// Phase 23: the row of unique `slot`'s index holding `tuple`.
    fn get_by_unique(
        &self,
        txn: &Self::Txn,
        slot: u8,
        tuple: &[Value],
    ) -> Result<Option<(RowId, Row)>, Error> {
        let _ = (txn, slot, tuple);
        panic!("this history target has no ordered indexes")
    }
}

impl HistoryTarget for Model {
    type Txn = ModelTxn;
    fn create_table(&mut self, def: TableDefInput) -> Result<(TableId, Timestamp), Error> {
        Model::create_table(self, def)
    }
    fn begin(&mut self) -> ModelTxn {
        Model::begin(self)
    }
    fn snapshot(&self, txn: &ModelTxn) -> Snapshot {
        txn.snapshot()
    }
    fn insert(&mut self, txn: &mut ModelTxn, table: TableId, row: Row) -> Result<RowId, Error> {
        txn.insert(self, table, row)
    }
    fn update(
        &mut self,
        txn: &mut ModelTxn,
        table: TableId,
        id: RowId,
        row: Row,
    ) -> Result<(), Error> {
        txn.update(self, table, id, row)
    }
    fn delete(&mut self, txn: &mut ModelTxn, table: TableId, id: RowId) -> Result<(), Error> {
        txn.delete(self, table, id)
    }
    fn update_columns(
        &mut self,
        txn: &mut ModelTxn,
        table: TableId,
        id: RowId,
        columns: &[(ColumnId, Value)],
    ) -> Result<(), Error> {
        txn.update_columns(self, table, id, columns)
    }
    // Phase 22: the model's ranges are on value tuples, independent of the key encoding.
    fn scan_prefix(
        &self,
        txn: &ModelTxn,
        table: TableId,
        prefix: &[Value],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        txn.scan_key_bounds(
            self,
            table,
            Bound::Included(prefix),
            Bound::Included(prefix),
        )
    }
    fn scan_key_bounds(
        &self,
        txn: &ModelTxn,
        table: TableId,
        lower: Bound<&[Value]>,
        upper: Bound<&[Value]>,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        txn.scan_key_bounds(self, table, lower, upper)
    }
    fn get_by_pk(
        &self,
        txn: &ModelTxn,
        table: TableId,
        key: &[Value],
    ) -> Result<Option<(RowId, Row)>, Error> {
        txn.get_by_pk(self, table, key)
    }
    fn scan(&self, txn: &ModelTxn, table: TableId) -> Result<Vec<(RowId, Row)>, Error> {
        txn.scan(self, table)
    }
    fn scan_range(
        &self,
        txn: &ModelTxn,
        table: TableId,
        range: &KeyRange,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        txn.scan_range(self, table, range)
    }
    fn commit(&mut self, txn: ModelTxn) -> Result<Option<Timestamp>, Error> {
        Model::commit(self, txn)
    }
    fn abort(&mut self, txn: ModelTxn) {
        Model::abort(self, txn);
    }
    fn gc(&mut self) {}
    fn table_def(&self, txn: &ModelTxn, table: TableId) -> Option<nexdb_core::TableDef> {
        self.table_def_at(table, txn.snapshot().read_ts)
    }
    fn alter_table(
        &mut self,
        table: TableId,
        change: &nexdb_core::SchemaChange,
    ) -> Result<Timestamp, Error> {
        Model::alter_table(self, table, change)
    }
    fn create_items_projection(&mut self) {
        self.record_other_ddl();
        self.projection_created = true;
    }
    fn scan_projection(
        &mut self,
        txn: &ModelTxn,
        filter: Option<&ValueRange>,
    ) -> Result<Vec<(RowId, Vec<Value>)>, Error> {
        let rows = txn.scan(self, TableId::ZERO)?;
        Ok(rows
            .into_iter()
            .map(|(id, row)| (id, row.values()[..3].to_vec()))
            .filter(|(_, v)| filter.is_none_or(|f| f.matches(&v[2])))
            .collect())
    }
    fn create_items_index(&mut self) {
        self.record_other_ddl();
        self.note_bitmap_index();
    }
    fn create_lines_indexes(&mut self, _lines: TableId) {
        for _ in 0..2 {
            self.record_other_ddl();
            self.note_bitmap_index();
        }
    }
    fn create_facet(&mut self, _lines: TableId) -> Result<(), Error> {
        self.create_facet_index();
        Ok(())
    }
    fn drop_facet(&mut self) -> Result<(), Error> {
        self.drop_facet_index()
    }
    fn facet_counts_filtered(
        &mut self,
        txn: &ModelTxn,
        table: TableId,
        facet: FacetTable,
        filters: &[FacetCond],
        selections: &[FacetCond],
        counts: &[u8],
    ) -> Result<FacetAnswer, Error> {
        if facet == FacetTable::LinesFacet {
            txn.facet_check(self, table)?;
        }
        let rows = txn.scan(self, table)?;
        Ok(facet_counts_of(&rows, facet, filters, selections, counts))
    }
    fn bitmap_query(
        &mut self,
        txn: &ModelTxn,
        table: TableId,
        facet: FacetTable,
        conds: &[FacetCond],
    ) -> Result<Vec<(RowId, Row)>, Error> {
        if facet == FacetTable::LinesFacet {
            txn.facet_check(self, table)?;
        }
        let slot = |p: u8| facet.columns()[usize::from(p)];
        Ok(txn
            .scan(self, table)?
            .into_iter()
            .filter(|(_, row)| {
                conds
                    .iter()
                    .all(|(p, vs)| vs.contains(&facet.code(*p, &row.values()[slot(*p)])))
            })
            .collect())
    }
    fn create_ordered(
        &mut self,
        slot: u8,
        table: TableId,
        columns: Vec<ColumnId>,
        unique: bool,
    ) -> Result<(), Error> {
        let r = self.create_ordered_index(table, columns, unique);
        let id = match &r {
            Ok(id) | Err(Error::UniqueViolation { index: id, .. }) => *id,
            Err(_) => return r.map(|_| ()),
        };
        self.ordered_slots.insert(slot, id);
        r.map(|_| ())
    }
    fn drop_ordered(&mut self, slot: u8) -> Result<(), Error> {
        let id = self.ordered_slots[&slot];
        self.drop_ordered_index(id)
    }
    fn drop_items_projection(&mut self) -> Result<(), Error> {
        if self.projection_dropped || !self.projection_created {
            return Err(Error::UnknownProjection {
                projection: nexdb_core::ProjectionId::ZERO,
            });
        }
        self.projection_dropped = true;
        self.record_other_ddl();
        Ok(())
    }
    fn index_range(
        &self,
        txn: &ModelTxn,
        slot: u8,
        bounds: &IndexBounds<'_>,
        limit: Option<usize>,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        bounds.check(ordered_slot(slot).1.len())?;
        Ok(txn
            .index_read(self, self.ordered_slots[&slot], bounds, limit)?
            .into_iter()
            .map(|(_, id, row)| (id, row))
            .collect())
    }
    fn index_entries(
        &self,
        txn: &ModelTxn,
        slot: u8,
        bounds: &IndexBounds<'_>,
        limit: Option<usize>,
    ) -> Result<Vec<(Vec<Value>, RowId)>, Error> {
        bounds.check(ordered_slot(slot).1.len())?;
        Ok(txn
            .index_read(self, self.ordered_slots[&slot], bounds, limit)?
            .into_iter()
            .map(|(tuple, id, _)| (tuple, id))
            .collect())
    }
    fn get_by_unique(
        &self,
        txn: &ModelTxn,
        slot: u8,
        tuple: &[Value],
    ) -> Result<Option<(RowId, Row)>, Error> {
        let bounds = IndexBounds {
            eq: tuple,
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        };
        bounds.check(ordered_slot(slot).1.len())?;
        Ok(txn
            .index_read(self, self.ordered_slots[&slot], &bounds, Some(1))?
            .into_iter()
            .next()
            .map(|(_, id, row)| (id, row)))
    }
    fn index_lookup(
        &mut self,
        txn: &ModelTxn,
        category: &Value,
    ) -> Result<Vec<(RowId, Row)>, Error> {
        let rows = txn.scan(self, TableId::ZERO)?;
        Ok(rows
            .into_iter()
            .filter(|(_, row)| row.values()[1] == *category)
            .collect())
    }
    fn facet_counts(&mut self, txn: &ModelTxn) -> Result<Vec<(Value, usize)>, Error> {
        let mut counts: std::collections::BTreeMap<Value, usize> = Default::default();
        for (_, row) in txn.scan(self, TableId::ZERO)? {
            *counts.entry(row.values()[1].clone()).or_default() += 1;
        }
        Ok(counts.into_iter().collect())
    }
    fn rebuild_index(&mut self) {}
    fn query(&mut self, txn: &ModelTxn, query: &Query) -> OpResult {
        // Phase 16: the snapshot's definition (a renamed or dropped column fails to bind, as in
        // the engine). Phase 22: the query's table by name (`items` or `lines`).
        let table = match txn.table(self, &query.table) {
            Ok(t) => t,
            Err(e) => return OpResult::Expected(Err(e)),
        };
        let def = self
            .table_def_at(table, txn.snapshot().read_ts)
            .expect("the table exists");
        match query.bind(&def) {
            Ok(bound) => OpResult::Expected(evaluate(&bound, txn.scan(self, table).unwrap())),
            Err(e) => OpResult::Expected(Err(e)),
        }
    }
    fn pump(&mut self, _steps: u32) {}
    fn compact(&mut self) {}
}

/// The filter of an `Op::ScanProjection` on `items.value`.
pub fn value_filter(lower: Bound<f64>, upper: Bound<f64>) -> ValueRange {
    ValueRange {
        column: ColumnId::new(2),
        lower: lower.map(Value::float),
        upper: upper.map(Value::float),
    }
}

/// Phase 16: what the generator knows of `items`' columns, to generate valid DDL.
#[derive(Default)]
struct GenSchema {
    /// Per slot added after creation (slots 4, 5, …): its name and whether it is live.
    added: Vec<(String, bool)>,
    /// `payload` (slot 3) was dropped.
    payload_dropped: bool,
    names: u32,
}

impl GenSchema {
    fn fresh_name(&mut self, prefix: &str) -> String {
        self.names += 1;
        format!("{prefix}{}", self.names)
    }

    /// A valid change: add (half the time, or when nothing else applies), rename or drop of a
    /// live added column or `payload` (never `id`, `category`, `value`).
    fn next_change(&mut self, rng: &mut ChaCha8Rng) -> nexdb_core::SchemaChange {
        use nexdb_core::SchemaChange;
        let mut live: Vec<u16> = self
            .added
            .iter()
            .enumerate()
            .filter(|(_, (_, l))| *l)
            .map(|(i, _)| u16::try_from(4 + i).expect("slots fit u16"))
            .collect();
        if !self.payload_dropped {
            live.push(3);
        }
        if live.is_empty() || rng.random_bool(0.5) {
            let nullable = rng.random_bool(0.5);
            let default = if nullable && rng.random_bool(0.5) {
                Value::Null
            } else {
                Value::Int64(rng.random_range(-3..4))
            };
            let name = self.fresh_name("x");
            self.added.push((name.clone(), true));
            return SchemaChange::AddColumn {
                column: ColumnDef {
                    name,
                    data_type: DataType::Int64,
                    nullable,
                },
                default,
            };
        }
        let c = live[rng.random_range(0..live.len())];
        if rng.random_bool(0.5) {
            let name = self.fresh_name("r");
            if c > 3 {
                self.added[usize::from(c) - 4].0.clone_from(&name);
            }
            SchemaChange::RenameColumn {
                column: ColumnId::new(c),
                name,
            }
        } else {
            if c == 3 {
                self.payload_dropped = true;
            } else {
                self.added[usize::from(c) - 4].1 = false;
            }
            SchemaChange::DropColumn {
                column: ColumnId::new(c),
            }
        }
    }
}

/// Executes a history on a fresh `items` table.
pub fn execute<T: HistoryTarget>(target: &mut T, ops: &[Op]) -> Vec<OpResult> {
    execute_with(target, ops, |_| {})
}

/// Like [`execute`], calling `after_end` after every commit (successful or not) and abort.
pub fn execute_with<T: HistoryTarget>(
    target: &mut T,
    ops: &[Op],
    mut after_end: impl FnMut(&T),
) -> Vec<OpResult> {
    execute_steps(target, ops, |target, i| {
        if matches!(ops[i], Op::Commit { .. } | Op::Abort { .. }) {
            after_end(target);
        }
    })
}

/// Like [`execute`], calling `after_op(target, i)` after op `i`.
///
/// # Panics
///
/// Panics if the history is malformed (an op for a transaction that is not open).
pub fn execute_steps<T: HistoryTarget>(
    target: &mut T,
    ops: &[Op],
    mut after_op: impl FnMut(&T, usize),
) -> Vec<OpResult> {
    let (table, _) = target.create_table(items_table()).unwrap();
    // Phase 22: the `lines` table exists only if the history uses it.
    let lines = ops
        .iter()
        .any(|op| match op {
            Op::LineInsert { .. }
            | Op::LineUpdate { .. }
            | Op::LineDelete { .. }
            | Op::LineGet { .. }
            | Op::ScanPrefix { .. }
            | Op::LinesScanRange { .. } => true,
            Op::UpdateColumns { target, .. } => matches!(target, PatchTarget::Lines { .. }),
            Op::Query { query, .. } => query.table == LINES,
            Op::CreateOrdered { slot } => ordered_slot(*slot).0 == LINES,
            Op::FacetCounts { table, .. } | Op::BitmapQuery { table, .. } => table.on_lines(),
            Op::CreateFacet | Op::DropFacet => true,
            _ => false,
        })
        .then(|| target.create_table(lines_table()).unwrap().0);
    let codes = ops
        .iter()
        .any(|op| match op {
            Op::CodeInsert { .. }
            | Op::CodeDelete { .. }
            | Op::CodeGet { .. }
            | Op::CodeScanPrefix { .. }
            | Op::CodeScanRange { .. } => true,
            Op::UpdateColumns { target, .. } => matches!(target, PatchTarget::Codes { .. }),
            Op::CreateOrdered { slot } => ordered_slot(*slot).0 == CODES,
            _ => false,
        })
        .then(|| target.create_table(codes_table()).unwrap().0);
    let lines_key = |order: i64, line: i64| [Value::Int64(order), Value::Int64(line)];
    // Each representation exists only if the history uses it; `Pump` alone creates the
    // projection (Phase 4 histories), unless the history uses the index.
    let uses_query = ops.iter().any(|op| matches!(op, Op::Query { .. }));
    let uses_index = uses_query
        || ops.iter().any(|op| {
            matches!(
                op,
                Op::IndexLookup { .. }
                    | Op::Facets { .. }
                    | Op::RebuildIndex
                    | Op::FacetCounts {
                        table: FacetTable::Items,
                        ..
                    }
                    | Op::BitmapQuery {
                        table: FacetTable::Items,
                        ..
                    }
            )
        });
    if ops.iter().any(|op| match op {
        Op::ScanProjection { .. } | Op::Compact | Op::Query { .. } => true,
        Op::Pump { .. } => !uses_index,
        _ => false,
    }) {
        target.create_items_projection();
    }
    if uses_index {
        target.create_items_index();
    }
    // Phase 24: the `lines` bitmap indexes, after the `items` one.
    if let Some(lines) = lines.filter(|_| {
        ops.iter().any(|op| {
            matches!(
                op,
                Op::FacetCounts {
                    table: FacetTable::Lines,
                    ..
                } | Op::BitmapQuery {
                    table: FacetTable::Lines,
                    ..
                }
            )
        })
    }) {
        target.create_lines_indexes(lines);
    }
    // Transactions that write; the others begin read-only.
    let writers: HashSet<u32> = ops
        .iter()
        .filter_map(|op| match op {
            Op::Insert { txn, .. }
            | Op::Update { txn, .. }
            | Op::Delete { txn, .. }
            | Op::LineInsert { txn, .. }
            | Op::LineUpdate { txn, .. }
            | Op::LineDelete { txn, .. }
            | Op::CodeInsert { txn, .. }
            | Op::CodeDelete { txn, .. }
            | Op::UpdateColumns { txn, .. } => Some(*txn),
            _ => None,
        })
        .collect();
    let mut open: HashMap<u32, T::Txn> = HashMap::new();
    let mut results = Vec::with_capacity(ops.len());
    // Phase 23: a slot's table.
    let slot_table = |slot: u8| match ordered_slot(slot).0 {
        ITEMS => table,
        LINES => lines.expect("lines"),
        _ => codes.expect("codes"),
    };
    for op in ops {
        let Some(id) = op.txn() else {
            let ddl = match op {
                Op::CreateOrdered { slot } => {
                    let (_, columns, unique) = ordered_slot(*slot);
                    Some(target.create_ordered(*slot, slot_table(*slot), columns, unique))
                }
                Op::DropOrdered { slot } => Some(target.drop_ordered(*slot)),
                Op::DropItemsProjection => Some(target.drop_items_projection()),
                Op::CreateFacet => Some(target.create_facet(lines.expect("lines"))),
                Op::DropFacet => Some(target.drop_facet()),
                _ => None,
            };
            if let Some(r) = ddl {
                results.push(r.map_or_else(OpResult::Failed, |()| OpResult::Altered));
                after_op(target, results.len() - 1);
                continue;
            }
            if let Op::AlterItems { change } = op {
                let r = match target.alter_table(table, change) {
                    Ok(_) => OpResult::Altered,
                    Err(e) => OpResult::Failed(e),
                };
                results.push(r);
                after_op(target, results.len() - 1);
                continue;
            }
            match op {
                Op::Pump { steps } => target.pump(*steps),
                Op::Compact => target.compact(),
                Op::RebuildIndex => target.rebuild_index(),
                _ => target.gc(),
            }
            results.push(OpResult::Collected);
            after_op(target, results.len() - 1);
            continue;
        };
        let result = match op {
            Op::Begin { .. } => {
                let txn = if writers.contains(&id) {
                    target.begin()
                } else {
                    target.begin_read_only()
                };
                let snapshot = target.snapshot(&txn);
                assert!(open.insert(id, txn).is_none(), "txn {id} begun twice");
                OpResult::Begun { snapshot }
            }
            Op::Insert { key, row, .. } => {
                let txn = open.get_mut(&id).unwrap();
                let row = row.to_row_for(target.table_def(txn, table).as_ref(), *key);
                match target.insert(txn, table, row) {
                    Ok(row_id) => OpResult::Inserted(row_id),
                    Err(e) => OpResult::Failed(e),
                }
            }
            Op::Update { key, row, .. } => {
                let txn = open.get_mut(&id).unwrap();
                // A read error (an LSM table's run read after a crash halt, Phase 13b) is the
                // operation's result; the model never fails a read.
                match target.get_by_pk(txn, table, &[Value::Int64(*key)]) {
                    Err(e) => OpResult::Failed(e),
                    Ok(None) => OpResult::KeyNotVisible,
                    Ok(Some((row_id, _))) => {
                        let row = row.to_row_for(target.table_def(txn, table).as_ref(), *key);
                        match target.update(txn, table, row_id, row) {
                            Ok(()) => OpResult::Done,
                            Err(e) => OpResult::Failed(e),
                        }
                    }
                }
            }
            Op::Delete { key, .. } => {
                let txn = open.get_mut(&id).unwrap();
                match target.get_by_pk(txn, table, &[Value::Int64(*key)]) {
                    Err(e) => OpResult::Failed(e),
                    Ok(None) => OpResult::KeyNotVisible,
                    Ok(Some((row_id, _))) => match target.delete(txn, table, row_id) {
                        Ok(()) => OpResult::Done,
                        Err(e) => OpResult::Failed(e),
                    },
                }
            }
            Op::GetByPk { key, .. } => target
                .get_by_pk(&open[&id], table, &[Value::Int64(*key)])
                .map_or_else(OpResult::Failed, OpResult::Row),
            Op::Scan { .. } => target
                .scan(&open[&id], table)
                .map_or_else(OpResult::Failed, OpResult::Rows),
            Op::ScanProjection { filter, .. } => {
                let filter = filter.map(|(l, u)| value_filter(l, u));
                target
                    .scan_projection(&open[&id], filter.as_ref())
                    .map_or_else(OpResult::Failed, OpResult::Projected)
            }
            Op::IndexLookup { category, .. } => {
                let category = Value::text(CATEGORIES[usize::from(*category)]);
                target
                    .index_lookup(&open[&id], &category)
                    .map_or_else(OpResult::Failed, OpResult::Rows)
            }
            Op::Facets { .. } => target
                .facet_counts(&open[&id])
                .map_or_else(OpResult::Failed, OpResult::Facets),
            Op::FacetCounts {
                table: facet,
                filters,
                selections,
                counts,
                ..
            } => {
                let t = match facet {
                    FacetTable::Items => table,
                    FacetTable::Lines | FacetTable::LinesFacet => lines.expect("lines"),
                };
                target
                    .facet_counts_filtered(&open[&id], t, *facet, filters, selections, counts)
                    .map_or_else(OpResult::Failed, |(matched, columns)| {
                        OpResult::FacetCounts { matched, columns }
                    })
            }
            Op::BitmapQuery {
                table: facet,
                conds,
                ..
            } => {
                let t = match facet {
                    FacetTable::Items => table,
                    FacetTable::Lines | FacetTable::LinesFacet => lines.expect("lines"),
                };
                target
                    .bitmap_query(&open[&id], t, *facet, conds)
                    .map_or_else(OpResult::Failed, OpResult::Rows)
            }
            Op::Query { query, .. } => target.query(&open[&id], query),
            Op::ScanRange { lower, upper, .. } => target
                .scan_range(&open[&id], table, &key_range(*lower, *upper))
                .map_or_else(OpResult::Failed, OpResult::Rows),
            Op::GetMany { step, columns, .. } => {
                let mut ids: Vec<RowId> = results
                    .iter()
                    .filter_map(|r| match r {
                        OpResult::Inserted(id) => Some(*id),
                        _ => None,
                    })
                    .collect();
                ids.sort_unstable();
                ids.dedup();
                let next = ids.last().map_or(0, |id| id.sequence + 1);
                ids.push(RowId::new(next));
                let ids: Vec<RowId> = ids.into_iter().step_by(usize::from(*step)).collect();
                let read = if *columns {
                    target.get_many_columns(&open[&id], table, &ids, &ITEMS_ID_CATEGORY)
                } else {
                    target.get_many(&open[&id], table, &ids)
                };
                read.map_or_else(OpResult::Failed, OpResult::Rows)
            }
            Op::LineInsert {
                order, line, spec, ..
            } => {
                let t = lines.expect("lines");
                match target.insert(open.get_mut(&id).unwrap(), t, spec.to_row(*order, *line)) {
                    Ok(row_id) => OpResult::Inserted(row_id),
                    Err(e) => OpResult::Failed(e),
                }
            }
            Op::LineUpdate {
                order, line, spec, ..
            } => {
                let t = lines.expect("lines");
                let txn = open.get_mut(&id).unwrap();
                match target.get_by_pk(txn, t, &lines_key(*order, *line)) {
                    Err(e) => OpResult::Failed(e),
                    Ok(None) => OpResult::KeyNotVisible,
                    Ok(Some((row_id, _))) => {
                        match target.update(txn, t, row_id, spec.to_row(*order, *line)) {
                            Ok(()) => OpResult::Done,
                            Err(e) => OpResult::Failed(e),
                        }
                    }
                }
            }
            Op::LineDelete { order, line, .. } => {
                let t = lines.expect("lines");
                let txn = open.get_mut(&id).unwrap();
                match target.get_by_pk(txn, t, &lines_key(*order, *line)) {
                    Err(e) => OpResult::Failed(e),
                    Ok(None) => OpResult::KeyNotVisible,
                    Ok(Some((row_id, _))) => match target.delete(txn, t, row_id) {
                        Ok(()) => OpResult::Done,
                        Err(e) => OpResult::Failed(e),
                    },
                }
            }
            Op::LineGet { order, line, .. } => target
                .get_by_pk(&open[&id], lines.expect("lines"), &lines_key(*order, *line))
                .map_or_else(OpResult::Failed, OpResult::Row),
            Op::UpdateColumns {
                target: patched,
                slots,
                ..
            } => {
                let (t, key) = match patched {
                    PatchTarget::Items { key } => (table, vec![Value::Int64(*key)]),
                    PatchTarget::Lines { order, line } => {
                        (lines.expect("lines"), lines_key(*order, *line).to_vec())
                    }
                    PatchTarget::Codes { code, day } => {
                        (codes.expect("codes"), code_key(*code, *day))
                    }
                };
                let columns: Vec<(ColumnId, Value)> = slots
                    .iter()
                    .map(|(c, v)| (ColumnId::new(*c), v.clone()))
                    .collect();
                let txn = open.get_mut(&id).unwrap();
                match target.get_by_pk(txn, t, &key) {
                    Err(e) => OpResult::Failed(e),
                    Ok(None) => OpResult::KeyNotVisible,
                    Ok(Some((row_id, _))) => {
                        match target.update_columns(txn, t, row_id, &columns) {
                            Ok(()) => OpResult::Done,
                            Err(e) => OpResult::Failed(e),
                        }
                    }
                }
            }
            Op::ScanPrefix { order, .. } => target
                .scan_prefix(&open[&id], lines.expect("lines"), &[Value::Int64(*order)])
                .map_or_else(OpResult::Failed, OpResult::Rows),
            Op::LinesScanRange { lower, upper, .. } => {
                let values = |b: &Bound<Vec<i64>>| match b {
                    Bound::Included(p) => {
                        Bound::Included(p.iter().map(|v| Value::Int64(*v)).collect::<Vec<_>>())
                    }
                    Bound::Excluded(p) => {
                        Bound::Excluded(p.iter().map(|v| Value::Int64(*v)).collect())
                    }
                    Bound::Unbounded => Bound::Unbounded,
                };
                let (lower, upper) = (values(lower), values(upper));
                target
                    .scan_key_bounds(
                        &open[&id],
                        lines.expect("lines"),
                        lower.as_ref().map(Vec::as_slice),
                        upper.as_ref().map(Vec::as_slice),
                    )
                    .map_or_else(OpResult::Failed, OpResult::Rows)
            }
            Op::CodeInsert { code, day, n, .. } => {
                let mut values = code_key(*code, *day);
                values.push(n.map_or(Value::Null, Value::Int64));
                match target.insert(
                    open.get_mut(&id).unwrap(),
                    codes.expect("codes"),
                    Row::new(values),
                ) {
                    Ok(row_id) => OpResult::Inserted(row_id),
                    Err(e) => OpResult::Failed(e),
                }
            }
            Op::CodeDelete { code, day, .. } => {
                let t = codes.expect("codes");
                let txn = open.get_mut(&id).unwrap();
                match target.get_by_pk(txn, t, &code_key(*code, *day)) {
                    Err(e) => OpResult::Failed(e),
                    Ok(None) => OpResult::KeyNotVisible,
                    Ok(Some((row_id, _))) => match target.delete(txn, t, row_id) {
                        Ok(()) => OpResult::Done,
                        Err(e) => OpResult::Failed(e),
                    },
                }
            }
            Op::CodeGet { code, day, .. } => target
                .get_by_pk(&open[&id], codes.expect("codes"), &code_key(*code, *day))
                .map_or_else(OpResult::Failed, OpResult::Row),
            Op::CodeScanPrefix { code, .. } => target
                .scan_prefix(&open[&id], codes.expect("codes"), &code_key(*code, 0)[..1])
                .map_or_else(OpResult::Failed, OpResult::Rows),
            Op::CodeScanRange { lower, upper, .. } => {
                let (lower, upper) = (code_bound(lower), code_bound(upper));
                target
                    .scan_key_bounds(
                        &open[&id],
                        codes.expect("codes"),
                        lower.as_ref().map(Vec::as_slice),
                        upper.as_ref().map(Vec::as_slice),
                    )
                    .map_or_else(OpResult::Failed, OpResult::Rows)
            }
            Op::IndexRead {
                slot,
                eq,
                lower,
                upper,
                limit,
                rows,
                ..
            } => {
                let txn = &open[&id];
                let bounds = IndexBounds {
                    eq,
                    lower: lower.as_ref(),
                    upper: upper.as_ref(),
                };
                if *rows {
                    target
                        .index_range(txn, *slot, &bounds, *limit)
                        .map_or_else(OpResult::Failed, OpResult::Rows)
                } else {
                    target
                        .index_entries(txn, *slot, &bounds, *limit)
                        .map_or_else(OpResult::Failed, OpResult::Entries)
                }
            }
            Op::GetByUnique { slot, tuple, .. } => target
                .get_by_unique(&open[&id], *slot, tuple)
                .map_or_else(OpResult::Failed, OpResult::Row),
            Op::Commit { .. } => {
                let txn = open.remove(&id).unwrap();
                match target.commit(txn) {
                    Ok(ts) => OpResult::Committed(ts),
                    Err(e) => OpResult::CommitFailed(e),
                }
            }
            Op::Abort { .. } => {
                target.abort(open.remove(&id).unwrap());
                OpResult::Aborted
            }
            Op::Gc
            | Op::Pump { .. }
            | Op::Compact
            | Op::RebuildIndex
            | Op::AlterItems { .. }
            | Op::CreateOrdered { .. }
            | Op::DropOrdered { .. }
            | Op::DropItemsProjection
            | Op::CreateFacet
            | Op::DropFacet => {
                unreachable!("handled above")
            }
        };
        results.push(result);
        after_op(target, results.len() - 1);
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_is_deterministic_and_well_formed() {
        let cfg = HistoryConfig::default();
        let ops = generate(7, &cfg);
        assert_eq!(ops, generate(7, &cfg));
        assert_ne!(ops, generate(8, &cfg));
        let begins = ops.iter().filter(|o| matches!(o, Op::Begin { .. })).count();
        let ends = ops
            .iter()
            .filter(|o| matches!(o, Op::Commit { .. } | Op::Abort { .. }))
            .count();
        assert_eq!((begins, ends), (cfg.transactions, cfg.transactions));
    }

    #[test]
    fn execution_produces_one_result_per_op() {
        let ops = generate(1, &HistoryConfig::default());
        let results = execute(&mut Model::new(), &ops);
        assert_eq!(results.len(), ops.len());
    }

    #[test]
    fn gc_ops_are_generated_only_when_enabled() {
        let cfg = HistoryConfig::default();
        assert!(!generate(3, &cfg).contains(&Op::Gc));
        let with_gc = HistoryConfig {
            gc_ratio: 0.05,
            ..cfg
        };
        let ops = generate(3, &with_gc);
        assert!(ops.contains(&Op::Gc));
        let results = execute(&mut Model::new(), &ops);
        assert_eq!(
            results
                .iter()
                .filter(|r| **r == OpResult::Collected)
                .count(),
            ops.iter().filter(|o| **o == Op::Gc).count()
        );
    }

    #[test]
    fn execute_steps_calls_back_after_every_op() {
        let cfg = HistoryConfig {
            gc_ratio: 0.1,
            projection_ratio: 0.2,
            ..HistoryConfig::default()
        };
        let ops = generate(5, &cfg);
        let mut calls = Vec::new();
        execute_steps(&mut Model::new(), &ops, |_, i| calls.push(i));
        assert_eq!(calls, (0..ops.len()).collect::<Vec<_>>());
    }

    #[test]
    fn insert_only_histories() {
        for s in 0..50 {
            let only = HistoryConfig {
                insert_only: true,
                ..HistoryConfig::default()
            };
            let ops = generate(s, &only);
            assert!(
                !ops.iter()
                    .any(|op| matches!(op, Op::Update { .. } | Op::Delete { .. })),
                "seed {s}: an update or delete in an insert-only history"
            );
            let explicit = HistoryConfig {
                insert_only: false,
                ..HistoryConfig::default()
            };
            assert_eq!(
                generate(s, &explicit),
                generate(s, &HistoryConfig::default())
            );
        }
    }

    #[test]
    fn range_ratio_zero_keeps_existing_histories() {
        // FNV-1a over the Debug form of 20 histories, recorded before `Op::ScanRange` existed.
        for (gc_ratio, expected) in [
            (0.0, 0xede6_ca43_8dfa_4358u64),
            (0.05, 0xa00f_bd0f_6592_c41d),
        ] {
            let cfg = HistoryConfig {
                gc_ratio,
                ..HistoryConfig::default()
            };
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for seed in 0..20 {
                for b in format!("{:?}", generate(seed, &cfg)).bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
            }
            assert_eq!(h, expected, "gc_ratio {gc_ratio}");
        }
    }

    #[test]
    fn range_bound_distribution() {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let n = 20_000;
        let (mut unbounded, mut included, mut excluded, mut single, mut empty, mut outside) =
            (0, 0, 0, 0, 0, 0);
        for _ in 0..n {
            let (l, u) = gen_range(&mut rng, 16);
            for side in [&l, &u] {
                match side {
                    Bound::Unbounded => unbounded += 1,
                    Bound::Included(v) => {
                        included += 1;
                        outside += i32::from(*v == -1 || *v == 16);
                    }
                    Bound::Excluded(v) => {
                        excluded += 1;
                        outside += i32::from(*v == -1 || *v == 16);
                    }
                }
            }
            single +=
                i32::from(matches!((l, u), (Bound::Included(a), Bound::Included(b)) if a == b));
            empty += i32::from(key_range(l, u).is_empty());
        }
        let share = |c: i32, total: i32| f64::from(c) / f64::from(total);
        assert!(share(single, n) > 0.09, "single-key ranges {single}");
        assert!(
            (0.05..0.25).contains(&share(empty, n)),
            "empty ranges {empty}"
        );
        assert!(
            share(unbounded, 2 * n) > 0.10
                && share(excluded, 2 * n) > 0.25
                && share(included, 2 * n) > 0.4
        );
        assert!(outside > 1_000, "bounds outside the key space occur");
    }

    #[test]
    fn generated_json_is_valid() {
        let mut rng = ChaCha8Rng::seed_from_u64(3);
        for _ in 0..200 {
            let text = gen_json(&mut rng);
            assert!(Json::parse(&text).is_ok(), "{text}");
        }
    }

    /// Phase 22 item 10: the model's tuple ranges (independent of the key encoding) equal the
    /// encoded `KeyRange::from_values` ranges on `lines` keys, for the bounds the histories
    /// draw, and a prefix is the one-order range; `update_columns` replaces only its slots.
    #[test]
    fn tuple_ranges_equal_encoded_ranges() {
        let mut m = Model::new();
        let (t, _) = m.create_table(lines_table()).unwrap();
        let mut rng = ChaCha8Rng::seed_from_u64(22);
        let mut tx = m.begin();
        for order in -1..5 {
            for line in -1..5 {
                if rng.random_bool(0.6) {
                    let row = gen_line_spec(&mut rng).to_row(order, line);
                    tx.insert(&mut m, t, row).unwrap();
                }
            }
        }
        m.commit(tx).unwrap();
        let tx = m.begin();
        let def = m.table_def_at(t, tx.snapshot().read_ts).unwrap();
        let ints = |p: &Vec<i64>| p.iter().map(|v| Value::Int64(*v)).collect::<Vec<_>>();
        for _ in 0..2_000 {
            let (lower, upper) = gen_lines_bounds(&mut rng);
            let (lower, upper) = (lower.as_ref().map(ints), upper.as_ref().map(ints));
            let (lower, upper) = (
                lower.as_ref().map(Vec::as_slice),
                upper.as_ref().map(Vec::as_slice),
            );
            let tuples = tx.scan_key_bounds(&m, t, lower, upper).unwrap();
            let range = KeyRange::from_values(&def, lower, upper).unwrap();
            assert_eq!(
                tuples,
                tx.scan_range(&m, t, &range).unwrap(),
                "{lower:?} {upper:?}"
            );
        }
        for order in -1..5 {
            let p = [Value::Int64(order)];
            let rows = HistoryTarget::scan_prefix(&m, &tx, t, &p).unwrap();
            assert!(rows.iter().all(|(_, r)| r.values()[0] == p[0]));
            let range = KeyRange::prefix(&def, &p).unwrap();
            assert_eq!(rows, tx.scan_range(&m, t, &range).unwrap());
        }
        // The `codes` table: `Text` keys with NULs, `ÿ` and U+10FFFF, `Date`s before the epoch.
        let (c, _) = m.create_table(codes_table()).unwrap();
        let mut tx = m.begin();
        for code in 0..8 {
            for day in 0..5 {
                let mut values = code_key(code, day);
                values.push(Value::Null);
                tx.insert(&mut m, c, Row::new(values)).unwrap();
            }
        }
        m.commit(tx).unwrap();
        let tx = m.begin();
        let def = m.table_def_at(c, tx.snapshot().read_ts).unwrap();
        for _ in 0..2_000 {
            let (lower, upper) = (
                code_bound(&gen_code_bound(&mut rng)),
                code_bound(&gen_code_bound(&mut rng)),
            );
            let (lower, upper) = (
                lower.as_ref().map(Vec::as_slice),
                upper.as_ref().map(Vec::as_slice),
            );
            let range = KeyRange::from_values(&def, lower, upper).unwrap();
            assert_eq!(
                tx.scan_key_bounds(&m, c, lower, upper).unwrap(),
                tx.scan_range(&m, c, &range).unwrap(),
                "{lower:?} {upper:?}"
            );
        }
        let mut tx = m.begin();
        let (id, before) = tx.scan(&m, t).unwrap()[0].clone();
        let slot = (ColumnId::new(3), Value::Int64(99));
        tx.update_columns(&m, t, id, std::slice::from_ref(&slot))
            .unwrap();
        let after = tx.get(&m, t, id).unwrap().unwrap();
        let mut want = before.values().to_vec();
        want[3] = slot.1;
        assert_eq!(after.values(), want.as_slice());
    }

    /// Statistical check of the generator's distributions over many histories.
    #[test]
    fn generator_distributions() {
        let cfg = HistoryConfig::default();
        let (mut data_ops, mut kinds) = (0f64, [0f64; 5]);
        let (mut txns, mut no_write_txns, mut aborts) = (0f64, 0f64, 0f64);
        let (mut rows, mut null_values, mut special_values, mut null_payloads) =
            (0f64, 0f64, 0f64, 0f64);
        let indicator = |b: bool| f64::from(u8::from(b));
        for seed in 0..2_000 {
            let mut writes: HashMap<u32, bool> = HashMap::new();
            for op in &generate(seed, &cfg) {
                let kind = match op {
                    Op::Begin { txn } => {
                        writes.insert(*txn, false);
                        continue;
                    }
                    Op::Gc
                    | Op::AlterItems { .. }
                    | Op::ScanRange { .. }
                    | Op::GetMany { .. }
                    | Op::ScanProjection { .. }
                    | Op::IndexLookup { .. }
                    | Op::Facets { .. }
                    | Op::FacetCounts { .. }
                    | Op::BitmapQuery { .. }
                    | Op::Query { .. }
                    | Op::RebuildIndex
                    | Op::Pump { .. }
                    | Op::Compact
                    | Op::LineInsert { .. }
                    | Op::LineUpdate { .. }
                    | Op::LineDelete { .. }
                    | Op::LineGet { .. }
                    | Op::UpdateColumns { .. }
                    | Op::ScanPrefix { .. }
                    | Op::LinesScanRange { .. }
                    | Op::CodeInsert { .. }
                    | Op::CodeDelete { .. }
                    | Op::CodeGet { .. }
                    | Op::CodeScanPrefix { .. }
                    | Op::CodeScanRange { .. }
                    | Op::CreateOrdered { .. }
                    | Op::DropOrdered { .. }
                    | Op::DropItemsProjection
                    | Op::CreateFacet
                    | Op::DropFacet
                    | Op::IndexRead { .. }
                    | Op::GetByUnique { .. } => continue,
                    Op::Commit { txn } | Op::Abort { txn } => {
                        txns += 1.0;
                        aborts += indicator(matches!(op, Op::Abort { .. }));
                        no_write_txns += indicator(!writes[txn]);
                        continue;
                    }
                    Op::Insert { .. } => 0,
                    Op::Update { .. } => 1,
                    Op::Delete { .. } => 2,
                    Op::GetByPk { .. } => 3,
                    Op::Scan { .. } => 4,
                };
                data_ops += 1.0;
                kinds[kind] += 1.0;
                if kind < 3 {
                    writes.insert(op.txn().unwrap(), true);
                }
                if let Op::Insert { row, .. } | Op::Update { row, .. } = op {
                    rows += 1.0;
                    null_values += indicator(row.value.is_none());
                    special_values +=
                        indicator(row.value.is_some_and(|v| !v.is_finite() || v == 0.0));
                    null_payloads += indicator(row.payload.is_none());
                }
            }
        }
        let close = |name: &str, actual: f64, expected: f64| {
            assert!(
                (actual - expected).abs() < 0.01,
                "{name}: {actual:.4}, expected {expected:.4}"
            );
        };
        // Data ops: 80 % from writing transactions (30/25/15/20/10), 20 % read-only (70/30).
        for (i, expected) in [0.24, 0.20, 0.12, 0.30, 0.14].into_iter().enumerate() {
            close(&format!("op kind {i}"), kinds[i] / data_ops, expected);
        }
        // Read-only 20 %, plus writing transactions (1..=5 ops) that drew only reads:
        // 0.8 * mean(0.3^n for n in 1..=5).
        let only_reads = (1..=5).map(|n| 0.3f64.powi(n)).sum::<f64>() / 5.0;
        close(
            "no-write transactions",
            no_write_txns / txns,
            0.2 + 0.8 * only_reads,
        );
        close("aborts", aborts / txns, 0.1);
        close("mean data ops per txn / 10", data_ops / txns / 10.0, 0.3);
        close("NULL value", null_values / rows, 0.1);
        close("special value", special_values / rows, 0.1);
        close("NULL payload", null_payloads / rows, 0.3);
    }
}
