//! Phase 24 (ADR-0032, spec "Facet paths", item 9): facet queries. A [`FacetQuery`] counts
//! the values of some columns of one table under a filter (applied to every count) and
//! selections (OR within a column, AND across columns, each counted column's own selection
//! left out: disjunctive), on one of three paths:
//!
//! - [`FacetPath::Bitmap`]: one `Txn::facet_counts_filtered` call, when every filter conjunct
//!   is an equality (or an `OR` of equalities) on a bitmap-indexed column and every selection
//!   and counted column has a bitmap index;
//! - [`FacetPath::Fetch`]: the bitmap candidates (`Txn::facet_candidates`) with the needed
//!   columns, then the whole filter, the selections and the counts evaluated on them;
//! - [`FacetPath::Scan`]: the table's stream of the needed columns (`Reader::rows`, or
//!   `Reader::table_columns` on a column-primary table), every filter, selection and count
//!   evaluated per batch.
//!
//! The automatic choice is `Bitmap` when it applies, else `Fetch` when the candidates'
//! estimate is within the storage's fraction of the table's rows, else `Scan`; a selection or
//! counted column without a bitmap index makes it `Scan`. A run-time `NotCovered` of an
//! automatic `Bitmap` or `Fetch` falls back to `Scan`, and the returned path says so.
//!
//! Phase 24b (ADR-0033): a column resolves to the lowest `(index, position)` that holds it
//! unbanded; a column addressed **by band** ([`FacetQuery::select_bands`],
//! [`FacetQuery::count_bands`]) to the lowest one that bands it, whose `Bands` the `Fetch`
//! and `Scan` paths apply (`Bands::band_value`), so the three paths count the same bands. A
//! banded position never answers a filter conjunct on the raw column.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::ops::Bound;

use crate::{BoundExpr, CmpOp, Expr, Query, ResultSet};
use rizzdb_core::profile::{self, Phase};
use rizzdb_core::{
    Bands, Batch, ColumnId, DataType, Error, IndexDef, IndexId, Result, RowId, TableDef, TableId,
    TableStorage, Value, ValueRange, coerce_shredded_scalar, json_extract_scalar,
    json_extract_typed,
};
use rizzdb_txn::{
    Candidates, Estimate, FacetCounts, FacetRequest, FacetSelect, IndexColumn, JsonBitmapPred,
};

use crate::cost::{BitmapCostInput, choose_bitmap_vs_scan};
use crate::kernels::{Layout, select};
use crate::plan::{
    BitmapCond, bitmap_index_on, equality_condition, expr_text, literal, position_name, position_on,
};
use crate::reader::Reader;

/// Phase 24b: how a selection or a count addresses its column: by value, or by band (band
/// numbers, `Value::Int64`, under the lowest `(index, position)` that bands the column). One
/// query uses a column in one way only (a mixed use is `InvalidQuery`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FacetBy {
    /// The column's values.
    Value,
    /// The column's bands.
    Band,
}

/// A typed range predicate on a JSON dot-path for [`FacetQuery`] (`ADR-0049`).
#[derive(Clone, Debug, PartialEq)]
pub struct JsonFacetRange {
    /// Name of the `DataType::Json` column.
    pub column: String,
    /// Dot-separated JSON path (optional leading `"$."`).
    pub path: String,
    /// Target scalar SQL type (`Int64`, `Float64`, `Text`, `Bool`).
    pub target_type: DataType,
    /// Lower bound.
    pub lower: Bound<Value>,
    /// Upper bound.
    pub upper: Bound<Value>,
}

/// A facet query on one table (spec "Query layer").
#[derive(Clone, Debug, PartialEq)]
pub struct FacetQuery {
    /// The table.
    pub table: String,
    /// Any boolean expression; its bitmap-answerable conjuncts become the request's filters,
    /// the rest is the residual (`Fetch` and `Scan` paths). Applied to every count. Always on
    /// raw values.
    pub filter: Option<Expr>,
    /// `(column, values, by)`: OR within, AND across, disjunctive; at most one per column. By
    /// band, `values` are band numbers.
    pub selections: Vec<(String, Vec<Value>, FacetBy)>,
    /// The counted columns, each by value or by band.
    pub counts: Vec<(String, FacetBy)>,
    /// JSON path selections (`(json_column, path, values)`): OR within `(column, path)`, AND
    /// across facets, disjunctive (`ADR-0049`).
    pub json_selections: Vec<(String, String, Vec<Value>)>,
    /// Counted JSON paths (`(json_column, path)`), returned in `FacetCounts::json_columns`
    /// (`ADR-0049`).
    pub json_counts: Vec<(String, String)>,
    /// Typed JSON path range filters applied to every count and `matched` (`ADR-0049`).
    pub json_ranges: Vec<JsonFacetRange>,
    /// A forced path (no fallback); `None` chooses by rule.
    pub force: Option<FacetPath>,
    /// Phase 63: `(fulltext index, query)`: only the rows the full-text query matches are
    /// counted (ANDed with the filter and the selections). See [`FacetQuery::matching`].
    pub text: Option<(String, String)>,
}

impl FacetQuery {
    /// A facet query on `table` with no filter, selection or count.
    pub fn table(table: &str) -> Self {
        Self {
            table: table.to_owned(),
            filter: None,
            selections: Vec::new(),
            counts: Vec::new(),
            json_selections: Vec::new(),
            json_counts: Vec::new(),
            json_ranges: Vec::new(),
            force: None,
            text: None,
        }
    }

    /// Phase 63: counts only the rows that the full-text `query` matches in the `FULLTEXT`
    /// index `index` (of this table). The match set restricts the bitmap request itself
    /// (`FacetRequest::rows`), so the counts and `matched` are exact on every path. The
    /// full-text index holds the latest committed state: a row committed or deleted after the
    /// snapshot is counted by its state at the snapshot, if at all.
    #[must_use]
    pub fn matching(mut self, index: &str, query: &str) -> Self {
        self.text = Some((index.to_owned(), query.to_owned()));
        self
    }

    /// Adds a filter (combined with an existing one by `AND`).
    #[must_use]
    pub fn filter(mut self, e: Expr) -> Self {
        self.filter = Some(match self.filter.take() {
            Some(f) => f.and(e),
            None => e,
        });
        self
    }

    /// Adds a selection: rows whose `column` is any of `values`.
    #[must_use]
    pub fn select(mut self, column: &str, values: Vec<Value>) -> Self {
        self.selections
            .push((column.to_owned(), values, FacetBy::Value));
        self
    }

    /// Adds a counted column.
    #[must_use]
    pub fn count(mut self, column: &str) -> Self {
        self.counts.push((column.to_owned(), FacetBy::Value));
        self
    }

    /// Adds a disjunctive JSON path selection (`ADR-0049`): rows where `path` inside `column`
    /// equals any of `values` (OR within `(column, path)`, AND across facets).
    #[must_use]
    pub fn select_json(mut self, column: &str, path: &str, values: Vec<Value>) -> Self {
        self.json_selections
            .push((column.to_owned(), path.to_owned(), values));
        self
    }

    /// Adds a counted JSON path (`ADR-0049`); counts are returned in `FacetCounts::json_columns`
    /// in the same order.
    #[must_use]
    pub fn count_json(mut self, column: &str, path: &str) -> Self {
        self.json_counts.push((column.to_owned(), path.to_owned()));
        self
    }

    /// Adds a typed JSON path range filter applied to every count and `matched` (`ADR-0049`).
    #[must_use]
    pub fn filter_json_range(
        mut self,
        column: &str,
        path: &str,
        target_type: DataType,
        lower: Bound<Value>,
        upper: Bound<Value>,
    ) -> Self {
        self.json_ranges.push(JsonFacetRange {
            column: column.to_owned(),
            path: path.to_owned(),
            target_type,
            lower,
            upper,
        });
        self
    }

    /// Phase 24b: a selection of bands of a banded column (OR within, AND across,
    /// disjunctive): rows whose band of `column` is any of `bands`, under the lowest
    /// `(index, position)` that bands `column`.
    #[must_use]
    pub fn select_bands(mut self, column: &str, bands: Vec<u8>) -> Self {
        self.selections.push((
            column.to_owned(),
            bands
                .into_iter()
                .map(|b| Value::Int64(i64::from(b)))
                .collect(),
            FacetBy::Band,
        ));
        self
    }

    /// Phase 24b: counts `column` by band (`(Value::Int64(band), rows)`, band order), under the
    /// lowest `(index, position)` that bands it; `FacetCounts::bands` gives its bounds.
    #[must_use]
    pub fn count_bands(mut self, column: &str) -> Self {
        self.counts.push((column.to_owned(), FacetBy::Band));
        self
    }

    /// The columns some selection or count addresses by band, in first-use order.
    pub fn banded(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        let uses = self
            .selections
            .iter()
            .map(|(c, _, by)| (c, *by))
            .chain(self.counts.iter().map(|(c, by)| (c, *by)));
        for (c, by) in uses {
            if by == FacetBy::Band && !out.contains(&c.as_str()) {
                out.push(c);
            }
        }
        out
    }

    /// Forces a path.
    #[must_use]
    pub fn force(mut self, path: FacetPath) -> Self {
        self.force = Some(path);
        self
    }
}

/// How a facet query is answered (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FacetPath {
    /// One filtered facet-count call over the bitmap indexes.
    Bitmap,
    /// The bitmap candidates fetched, then evaluated.
    Fetch,
    /// The table's scan, evaluated.
    Scan,
}

/// A planned facet query.
struct FacetPlan {
    table: TableId,
    def: TableDef,
    /// The whole bound filter (evaluated on the `Fetch` and `Scan` paths).
    filter: Option<BoundExpr>,
    /// The filter's bitmap-answerable conjuncts (index position, values).
    conds: Vec<BitmapCond>,
    /// The other conjuncts.
    residual: Option<BoundExpr>,
    /// Per selection: its column and values (band numbers for a banded column).
    selections: Vec<(ColumnId, Vec<Value>)>,
    /// The counted columns.
    counts: Vec<ColumnId>,
    /// Bound JSON path selections: `(json_col, norm_path, values)`.
    json_selections: Vec<(ColumnId, String, Vec<Value>)>,
    /// Bound counted JSON paths: `(json_col, norm_path)`.
    json_counts: Vec<(ColumnId, String)>,
    /// Bound JSON path range filters: `(json_col, norm_path, target_type, ValueRange)`.
    json_ranges: Vec<(ColumnId, String, DataType, ValueRange)>,
    /// Lowest-id live `IndexKind::JsonBitmap` for each referenced JSON column that has one.
    json_indexes: BTreeMap<ColumnId, IndexId>,
    /// Whether every referenced JSON column has a live `JsonBitmap` index.
    json_indexed: bool,
    /// Phase 24b: the columns addressed by band, each with the lowest `(index, position)`
    /// that bands it and its bands.
    banded: BTreeMap<ColumnId, (IndexDef, u8, Bands)>,
    /// The engine request, if every selection and counted column has a bitmap index.
    request: Option<FacetRequest>,
    /// The columns the `Fetch` and `Scan` paths read, ascending.
    needed: Vec<ColumnId>,
    path: FacetPath,
    forced: bool,
    /// The `Fetch` path's candidates estimate, when the automatic choice asked for one.
    estimate: Option<Estimate>,
    /// Phase 63: the full-text match (row sequences), when the query has one; Phase 66: and
    /// the rows of ordered ranges.
    rows: Option<Candidates>,
    /// Phase 66: the rows outside ordered ranges, left out.
    rows_not: Option<Candidates>,
}

fn invalid(message: String) -> Error {
    Error::InvalidQuery { message }
}

impl FacetPlan {
    /// The bands of `c` if it is addressed by band.
    fn bands(&self, c: ColumnId) -> Option<&Bands> {
        self.banded.get(&c).map(|(_, _, b)| b)
    }

    /// A value of column `c` as the query compares it: its band if `c` is addressed by band.
    fn code(&self, c: ColumnId, v: Value) -> Value {
        match self.bands(c) {
            Some(b) => b.band_value(&v),
            None => v,
        }
    }

    fn has_json_facets(&self) -> bool {
        !self.json_selections.is_empty()
            || !self.json_counts.is_empty()
            || !self.json_ranges.is_empty()
    }
}

fn plan_facets(reader: &impl Reader, q: &FacetQuery) -> Result<FacetPlan> {
    let table = reader.table_id(&q.table)?;
    let def = reader.table_def(table)?;
    let indexes = reader.indexes_of(table);
    let mut query = Query::table(&q.table);
    query.filter.clone_from(&q.filter);
    let filter = query.bind(&def)?.filter.map(crate::rewrite::simplify_expr);
    let column = |name: &str| {
        def.live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: name.to_owned(),
            })
    };
    // Phase 24b: one way per column (review of items 7–8, M1): a column used both by value
    // and by band is refused, on every path.
    let mut by: BTreeMap<&str, FacetBy> = BTreeMap::new();
    let uses = q
        .selections
        .iter()
        .map(|(c, _, b)| (c, *b))
        .chain(q.counts.iter().map(|(c, b)| (c, *b)));
    for (name, b) in uses {
        if *by.entry(name.as_str()).or_insert(b) != b {
            return Err(invalid(format!(
                "column {name:?} is used both by value and by band in one facet query"
            )));
        }
    }
    // The columns addressed by band, each resolved to the lowest position that bands it; on
    // every path, since the scan path has no bounds of its own.
    let mut banded = BTreeMap::new();
    for name in q.banded() {
        let c = column(name)?;
        let (index, position) = position_on(&indexes, c, true).ok_or_else(|| {
            invalid(format!(
                "column {name:?} has no banded bitmap index position for a band selection or count"
            ))
        })?;
        let bands = index.bitmap_positions()[usize::from(position)]
            .bands
            .clone()
            .expect("a banded position");
        banded.insert(c, (index.clone(), position, bands));
    }
    // The filter's conjuncts: exactly answered by a bitmap index (an equality or an `OR` of
    // equalities on a column a bitmap index holds, of an index type: `is_index_type`), or
    // residual. A column addressed by band keeps its raw conjuncts residual: one column
    // through two positions is not one request (engine rule), and its other uses are by band.
    let mut conds = Vec::new();
    let mut rest = Vec::new();
    for e in filter
        .as_ref()
        .map(BoundExpr::conjuncts)
        .unwrap_or_default()
    {
        let exact = equality_condition(&def, e).and_then(|(c, values)| {
            if banded.contains_key(&c) {
                return None;
            }
            let (index, position) = bitmap_index_on(&def, &indexes, c)?;
            def.columns[c.index()]
                .data_type
                .is_key_type()
                .then(|| BitmapCond {
                    index: index.clone(),
                    position,
                    values,
                })
        });
        match exact {
            Some(cond) => conds.push(cond),
            None => rest.push(e.clone()),
        }
    }
    // Phase 66 (ISS-0035): range conjuncts an ordered index answers become a row set (its
    // entries in the range, no row read), so the request stays on the bitmap path.
    // ADR-0044: range conjuncts on a column a banded position holds become a condition on
    // the bands they touch, and the edge bands' rows outside the range are left out.
    let (band_conds, band_out) = if q.force.is_none() {
        // A column the request reaches by value (an equality, a selection, a count) keeps
        // its range off the bands: one column through two positions is not one request.
        let mut taken: BTreeSet<ColumnId> = conds.iter().map(BitmapCond::column).collect();
        for (name, b) in q
            .selections
            .iter()
            .map(|(c, _, b)| (c, *b))
            .chain(q.counts.iter().map(|(c, b)| (c, *b)))
        {
            if b == FacetBy::Value {
                taken.insert(column(name)?);
            }
        }
        banded_ranges(reader, &def, &indexes, &conds, &taken, &mut rest)?
    } else {
        (Vec::new(), None)
    };
    let mut ranged = if q.force.is_none() {
        ordered_ranges(reader, &def, &indexes, &conds, &mut rest)?
    } else {
        RangeRows::default()
    };
    conds.extend(band_conds);
    if let Some(out) = band_out {
        ranged.rows_not = Some(match ranged.rows_not.take() {
            Some(prev) => prev.or(&out),
            None => out,
        });
    }
    let residual = rest
        .into_iter()
        .reduce(|a, b| BoundExpr::And(Box::new(a), Box::new(b)));
    let mut selections: Vec<(ColumnId, Vec<Value>)> = Vec::new();
    for (name, values, _) in &q.selections {
        let c = column(name)?;
        let data_type = def.columns[c.index()].data_type;
        match banded.get(&c) {
            Some((_, _, b)) => {
                if let Some(v) = values.iter().find(|v| {
                    !matches!(v, Value::Int64(n) if usize::try_from(*n).is_ok_and(|n| n <= b.len()))
                }) {
                    return Err(invalid(format!(
                        "{v:?} is not a band of column {name:?} (bands 0..={})",
                        b.len()
                    )));
                }
            }
            None => {
                if let Some(v) = values.iter().find(|v| !data_type.admits(v)) {
                    return Err(invalid(format!("{v:?} is not a value of column {name:?}")));
                }
            }
        }
        if selections.iter().any(|(x, _)| *x == c) {
            return Err(invalid(format!("two selections on column {name:?}")));
        }
        selections.push((c, values.clone()));
    }
    let counts = q
        .counts
        .iter()
        .map(|(name, _)| column(name))
        .collect::<Result<Vec<_>>>()?;
    // Bind JSON path selections, counts, and typed range filters (`ADR-0049`).
    let json_col = |name: &str| -> Result<ColumnId> {
        let c = column(name)?;
        if def.columns[c.index()].data_type != DataType::Json {
            return Err(invalid(format!("column {name:?} is not of type Json")));
        }
        Ok(c)
    };
    let norm_json_path = |raw: &str| -> Result<String> {
        let p = raw.strip_prefix("$.").unwrap_or(raw);
        if p.is_empty() {
            return Err(invalid("empty JSON facet path".to_owned()));
        }
        Ok(p.to_owned())
    };
    let mut json_selections: Vec<(ColumnId, String, Vec<Value>)> =
        Vec::with_capacity(q.json_selections.len());
    for (col_name, raw_path, values) in &q.json_selections {
        let c = json_col(col_name)?;
        let path = norm_json_path(raw_path)?;
        if json_selections
            .iter()
            .any(|(x, p, _)| *x == c && *p == path)
        {
            return Err(invalid(format!(
                "two selections on JSON path {col_name}.{path}"
            )));
        }
        json_selections.push((c, path, values.clone()));
    }
    let mut json_counts: Vec<(ColumnId, String)> = Vec::with_capacity(q.json_counts.len());
    for (col_name, raw_path) in &q.json_counts {
        let c = json_col(col_name)?;
        let path = norm_json_path(raw_path)?;
        json_counts.push((c, path));
    }
    let mut json_ranges: Vec<(ColumnId, String, DataType, ValueRange)> =
        Vec::with_capacity(q.json_ranges.len());
    for jr in &q.json_ranges {
        let c = json_col(&jr.column)?;
        let path = norm_json_path(&jr.path)?;
        if !matches!(
            jr.target_type,
            DataType::Int64 | DataType::Float64 | DataType::Text | DataType::Bool
        ) {
            return Err(invalid(format!(
                "unsupported JSON range target type {:?}",
                jr.target_type
            )));
        }
        for b in [&jr.lower, &jr.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = b
                && !jr.target_type.admits(v)
            {
                return Err(invalid(format!(
                    "{v:?} is not admitted by JSON range type {:?}",
                    jr.target_type
                )));
            }
        }
        json_ranges.push((
            c,
            path,
            jr.target_type,
            ValueRange {
                column: c,
                lower: jr.lower.clone(),
                upper: jr.upper.clone(),
            },
        ));
    }
    let mut json_cols_used: BTreeSet<ColumnId> = BTreeSet::new();
    for (c, _, _) in &json_selections {
        json_cols_used.insert(*c);
    }
    for (c, _) in &json_counts {
        json_cols_used.insert(*c);
    }
    for (c, _, _, _) in &json_ranges {
        json_cols_used.insert(*c);
    }
    let mut json_indexes: BTreeMap<ColumnId, IndexId> = BTreeMap::new();
    for &c in &json_cols_used {
        if let Some(idx) = indexes
            .iter()
            .filter(|i| i.json_bitmap_column() == Some(c))
            .min_by_key(|i| i.id)
        {
            json_indexes.insert(c, idx.id);
        }
    }
    let has_json_facets = !json_cols_used.is_empty();
    let json_indexed = json_cols_used.iter().all(|c| json_indexes.contains_key(c));
    // A column's position: the banded one it resolved to, else the lowest unbanded one.
    let position_of = |c: ColumnId| match banded.get(&c) {
        Some((index, p, _)) => Some(IndexColumn::new(index.id, *p)),
        None => bitmap_index_on(&def, &indexes, c).map(|(i, p)| IndexColumn::new(i.id, p)),
    };
    // Phase 63: the full-text match, as row sequences.
    let rows = match &q.text {
        Some((index, text)) => {
            let hits = reader.fts_search(index, text, None, 0)?;
            if hits.table_def.id != table {
                return Err(invalid(format!(
                    "fulltext index {index:?} is not an index of {:?}",
                    def.name
                )));
            }
            Some(Candidates::from_u32(&hits.matched))
        }
        None => None,
    };
    let rows = match (rows, ranged.rows) {
        (Some(a), Some(b)) => Some(a.and(&b)),
        (a, b) => a.or(b),
    };
    let rows_not = ranged.rows_not;
    let request_raw = (|| {
        Some(FacetRequest {
            rows: rows.clone(),
            rows_not: rows_not.clone(),
            table,
            filters: conds.iter().map(BitmapCond::select).collect(),
            selections: selections
                .iter()
                .map(|(c, values)| {
                    let at = position_of(*c)?;
                    Some(FacetSelect::new(at.index, at.position, values.clone()))
                })
                .collect::<Option<_>>()?,
            counts: counts
                .iter()
                .map(|c| position_of(*c))
                .collect::<Option<_>>()?,
        })
    })();
    let scalar_all_indexed = request_raw.is_some();
    // A request naming no scalar index is omitted unless forced on a scalar-only query.
    let request = request_raw.filter(|r| {
        (q.force.is_some() && !has_json_facets)
            || !(r.filters.is_empty() && r.counts.is_empty() && r.selections.is_empty())
    });
    let mut needed: Vec<ColumnId> = selections.iter().map(|(c, _)| *c).collect();
    needed.extend(&counts);
    needed.extend(&json_cols_used);
    if let Some(f) = &filter {
        f.columns(&mut needed);
    }
    needed.sort_unstable();
    needed.dedup();
    let mut estimate = None;
    let can_bitmap = if has_json_facets {
        scalar_all_indexed && json_indexed
    } else {
        request.is_some()
    };
    let path = match (q.force, can_bitmap, &request) {
        (Some(FacetPath::Bitmap), false, _) => {
            return Err(invalid(format!(
                "a selection or counted column of {:?} has no bitmap index",
                def.name
            )));
        }
        (Some(FacetPath::Fetch), _, None) if !has_json_facets || !json_indexed => {
            return Err(invalid(format!(
                "a selection or counted column of {:?} has no bitmap index",
                def.name
            )));
        }
        (Some(FacetPath::Bitmap), true, _) if residual.is_some() => {
            return Err(invalid(format!(
                "the bitmap facet path cannot answer the filter conjunct {}",
                expr_text(&def, residual.as_ref().expect("a residual"))
            )));
        }
        (Some(path), _, _) => path,
        (None, true, _) if residual.is_none() => FacetPath::Bitmap,
        (None, _, None) => FacetPath::Scan,
        (None, _, Some(r)) => {
            estimate = reader.facet_candidates_estimate(r);
            let mut filter_conjuncts = 0usize;
            if let Some(f) = &filter {
                f.for_each_conjunct(&mut |_| filter_conjuncts += 1);
            }
            let within = estimate.is_some_and(|e| {
                choose_bitmap_vs_scan(BitmapCostInput {
                    storage: def.storage,
                    rows: e.rows,
                    candidates: e.candidates,
                    scan_cols: needed.len(),
                    fetch_cols: needed.len(),
                    filter_conjuncts,
                    residual_conjuncts: filter_conjuncts,
                    is_facet_fetch: true,
                })
            });
            if within {
                FacetPath::Fetch
            } else {
                FacetPath::Scan
            }
        }
    };
    Ok(FacetPlan {
        table,
        def,
        filter,
        conds,
        residual,
        selections,
        counts,
        json_selections,
        json_counts,
        json_ranges,
        json_indexes,
        json_indexed,
        banded,
        request,
        needed,
        path,
        forced: q.force.is_some(),
        estimate,
        rows,
        rows_not,
    })
}

/// The range conjuncts (`<`, `<=`, `>`, `>=`) of `rest` on `c`, taken out: their bounds,
/// tightened.
fn take_range(
    rest: &mut Vec<BoundExpr>,
    c: ColumnId,
) -> (std::ops::Bound<Value>, std::ops::Bound<Value>) {
    use std::ops::Bound;
    let (mut lower, mut upper) = (Bound::Unbounded, Bound::Unbounded);
    rest.retain(|e| {
        let Some((x, op, v)) = e.as_column_cmp() else {
            return true;
        };
        if x != c {
            return true;
        }
        let (l, u) = match op {
            CmpOp::Gt => (Bound::Excluded(v.clone()), Bound::Unbounded),
            CmpOp::Ge => (Bound::Included(v.clone()), Bound::Unbounded),
            CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v.clone())),
            CmpOp::Le => (Bound::Unbounded, Bound::Included(v.clone())),
            CmpOp::Eq | CmpOp::Ne => return true,
        };
        lower = crate::plan::tighter(lower.clone(), l, true);
        upper = crate::plan::tighter(upper.clone(), u, false);
        false
    });
    (lower, upper)
}

/// The columns ranged by `<`, `<=`, `>`, `>=` in `rest` (not `Float64`, a value of the
/// column's type), in order of first use.
fn ranged_columns(def: &TableDef, rest: &[BoundExpr]) -> Vec<ColumnId> {
    let mut ranged: Vec<ColumnId> = Vec::new();
    for e in rest {
        if let Some((c, op, v)) = e.as_column_cmp()
            && matches!(op, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge)
            && def.columns.get(c.index()).is_some_and(|d| {
                d.data_type != rizzdb_core::DataType::Float64 && d.data_type.admits(v)
            })
            && !ranged.contains(&c)
        {
            ranged.push(c);
        }
    }
    ranged
}

/// How band `b` of `bands` (its values `[bounds[b−1], bounds[b])`, unbounded at the ends)
/// stands to the range `(lower, upper)`: `Some(true)` wholly inside, `Some(false)` partly
/// (an edge band), `None` outside. Decided on the bounds alone, so a band whose values all
/// lie in the range but not provably so is an edge band (its rows are checked).
fn band_in_range(
    bands: &Bands,
    b: usize,
    lower: &std::ops::Bound<Value>,
    upper: &std::ops::Bound<Value>,
) -> Option<bool> {
    use std::ops::Bound;
    let bounds = bands.bounds();
    let lo = b.checked_sub(1).map(|i| &bounds[i]); // `None`: unbounded below
    let hi = bounds.get(b); // `None`: unbounded above
    // Outside: every value below the lower bound or above the upper one.
    let below = match (lower, hi) {
        (Bound::Included(l) | Bound::Excluded(l), Some(h)) => h <= l,
        _ => false,
    };
    let above = match (upper, lo) {
        (Bound::Included(u), Some(lo)) => lo > u,
        (Bound::Excluded(u), Some(lo)) => lo >= u,
        _ => false,
    };
    if below || above {
        return None;
    }
    let from_lower = match (lower, lo) {
        (Bound::Unbounded, _) => true,
        (Bound::Included(l), Some(lo)) => lo >= l,
        (Bound::Excluded(l), Some(lo)) => lo > l,
        (_, None) => false,
    };
    let to_upper = match (upper, hi) {
        (Bound::Unbounded, _) => true,
        // Every value `< h ≤ u` is in the range.
        (Bound::Included(u) | Bound::Excluded(u), Some(h)) => h <= u,
        (_, None) => false,
    };
    Some(from_lower && to_upper)
}

/// ADR-0044: the range conjuncts of `rest` on a column that a banded bitmap position holds,
/// taken out of `rest`: per column, a condition on the bands the range touches (exact as a
/// bitmap condition: the engine rechecks rows changed since its capture), and the rows of its
/// edge bands (partly in the range) that the request's exact conditions `exact` keep and whose
/// value lies outside the range, returned to be left out of the request: the edge rows less an
/// ordered index's entries in the edge bands' parts of the range when an index leading with
/// the column is readable, else read by row. A column stays in `rest` (for the ordered index or the scan)
/// when the engine gives no set of the edge bands' rows (this transaction's own writes, an
/// index not covering the snapshot), when those rows are more than half the table's (reading
/// them would cost more than a scan of the column), or when the range touches no band.
fn banded_ranges(
    reader: &impl Reader,
    def: &TableDef,
    indexes: &[IndexDef],
    exact: &[BitmapCond],
    taken: &BTreeSet<ColumnId>,
    rest: &mut Vec<BoundExpr>,
) -> Result<(Vec<BitmapCond>, Option<Candidates>)> {
    let mut conds = Vec::new();
    let mut out: Option<Candidates> = None;
    for c in ranged_columns(def, rest) {
        if taken.contains(&c) {
            continue;
        }
        let Some((index, position)) = position_on(indexes, c, true) else {
            continue;
        };
        let bands = index.bitmap_positions()[usize::from(position)]
            .bands
            .clone()
            .expect("a banded position");
        let mut trial = rest.clone();
        let (lower, upper) = take_range(&mut trial, c);
        let (mut touched, mut edges, mut edge_bands) = (Vec::new(), Vec::new(), Vec::new());
        for b in 0..=bands.len() {
            if let Some(inside) = band_in_range(&bands, b, &lower, &upper) {
                let v = Value::Int64(i64::try_from(b).expect("at most 255 bands"));
                if !inside {
                    edges.push(v.clone());
                    edge_bands.push(b);
                }
                touched.push(v);
            }
        }
        if touched.is_empty() {
            continue;
        }
        let mut outside = Candidates::new();
        if !edges.is_empty() {
            let request = FacetRequest {
                table: def.id,
                rows: None,
                rows_not: None,
                // Only the edge rows the request's exact conditions keep (on other columns:
                // `taken`) can match it: the rest are not read.
                filters: std::iter::once(FacetSelect::new(index.id, position, edges))
                    .chain(
                        exact
                            .iter()
                            .map(|e| FacetSelect::new(e.index.id, e.position, e.values.clone())),
                    )
                    .collect(),
                selections: Vec::new(),
                counts: vec![IndexColumn::new(index.id, position)],
            };
            let edge_rows = match reader.try_facet_matched_rows(&request) {
                Ok(Some(rows)) => rows,
                Ok(None) | Err(Error::NotCovered { .. }) => continue,
                Err(e) => return Err(e),
            };
            let table_rows = reader.table_rows_estimate(def.id).unwrap_or(u64::MAX);
            if edge_rows.len().saturating_mul(2) > table_rows {
                continue;
            }
            let ordered = indexes.iter().find(|i| {
                i.is_ordered()
                    && i.ordered_columns().first() == Some(&c)
                    && reader.index_readable(i.id)
            });
            outside = match ordered {
                // The edge rows in the range are an ordered index's entries in each edge band's
                // part of the range (contiguous entries, no row read); the rest are outside.
                Some(ordered) => {
                    let index_cols = ordered.ordered_index_columns(def);
                    let bounds = bands.bounds();
                    let mut inside = Candidates::new();
                    for &b in &edge_bands {
                        use std::ops::Bound;
                        let lo = b
                            .checked_sub(1)
                            .map_or(Bound::Unbounded, |i| Bound::Included(bounds[i].clone()));
                        let hi = bounds
                            .get(b)
                            .map_or(Bound::Unbounded, |h| Bound::Excluded(h.clone()));
                        let range = rizzdb_core::KeyRange::index(
                            &index_cols,
                            &[],
                            crate::plan::tighter(lower.clone(), lo, true).as_ref(),
                            crate::plan::tighter(upper.clone(), hi, false).as_ref(),
                        )?;
                        let batch = reader.index_range_keep_columns(
                            def.id,
                            ordered.id,
                            &range,
                            &rizzdb_txn::IndexKeep::All,
                            &[],
                        )?;
                        crate::budget::charge_batch(&batch);
                        crate::budget::check()?;
                        inside = inside.or(&Candidates::from_sorted(
                            batch.row_ids.iter().map(|id| id.sequence),
                        ));
                    }
                    edge_rows.and_not(&inside)
                }
                None => {
                    let ids: Vec<RowId> = edge_rows.iter().map(RowId::new).collect();
                    let batch = reader.fetch_rows_columns(def.id, &ids, &[c])?;
                    crate::budget::charge_batch(&batch);
                    crate::budget::check()?;
                    let range = rizzdb_core::ValueRange {
                        column: c,
                        lower: lower.clone(),
                        upper: upper.clone(),
                    };
                    let column = &batch.columns[0];
                    let seqs = (0..batch.row_ids.len())
                        .filter(|r| !range.matches(&column.get(*r)))
                        .map(|r| batch.row_ids[r].sequence);
                    Candidates::from_sorted(seqs)
                }
            };
        }
        *rest = trial;
        conds.push(BitmapCond {
            index: index.clone(),
            position,
            values: touched,
        });
        out = Some(match out.take() {
            Some(prev) => prev.or(&outside),
            None => outside,
        });
    }
    Ok((conds, out))
}

/// Phase 66 (ISS-0035): range conjuncts as row sets. [`ordered_ranges`]' answer: the rows meeting
/// them (`rows`, intersected), and the rows of a non-nullable column outside its range when
/// those are fewer (`rows_not`, united: the request leaves them out of the visible rows).
#[derive(Default)]
struct RangeRows {
    rows: Option<Candidates>,
    rows_not: Option<Candidates>,
}

/// Phase 66 (ISS-0035): the range conjuncts of `rest` that a readable ordered index answers
/// exactly, taken out of `rest`. A column ranged by `<`, `<=`, `>`, `>=` (not `Float64`) is
/// answered by the ordered index whose columns are an equality prefix (single-value equalities
/// of `conds`) followed by it, the longest prefix first: the index entries in the range, read
/// without their rows (an empty projection), with the transaction's own writes. NULLs meet no
/// range, and `KeyRange::index` excludes them. For a non-nullable column whose range holds more
/// than half of the prefix's entries (storage estimates), the entries outside it are read
/// instead and left out (every row of the prefix has one entry).
fn ordered_ranges(
    reader: &impl Reader,
    def: &TableDef,
    indexes: &[IndexDef],
    conds: &[BitmapCond],
    rest: &mut Vec<BoundExpr>,
) -> Result<RangeRows> {
    use std::ops::Bound;
    let eq_of = |c: ColumnId| {
        conds.iter().find_map(|cond| match cond.values.as_slice() {
            [v] if cond.column() == c && !cond.banded() => Some(v.clone()),
            _ => None,
        })
    };
    let ranged = ranged_columns(def, rest);
    let read = |index: &IndexDef, range: &rizzdb_core::KeyRange| -> Result<Candidates> {
        let batch = reader.index_range_keep_columns(
            def.id,
            index.id,
            range,
            &rizzdb_txn::IndexKeep::All,
            &[],
        )?;
        crate::budget::charge_batch(&batch);
        crate::budget::check()?;
        Ok(profile::timed(Phase::SetBuild, || {
            Candidates::from_sorted(batch.row_ids.iter().map(|id| id.sequence))
        }))
    };
    let flip = |b: &Bound<Value>| match b {
        Bound::Included(v) => Bound::Excluded(v.clone()),
        Bound::Excluded(v) => Bound::Included(v.clone()),
        Bound::Unbounded => Bound::Unbounded,
    };
    let mut out = RangeRows::default();
    for c in ranged {
        // The index with the longest equality prefix before `c`, then the lowest id.
        let best = indexes
            .iter()
            .filter(|i| i.is_ordered() && reader.index_readable(i.id))
            .filter_map(|i| {
                let cols = i.ordered_columns();
                let at = cols.iter().position(|x| *x == c)?;
                let eq = cols[..at]
                    .iter()
                    .map(|x| eq_of(*x))
                    .collect::<Option<Vec<_>>>()?;
                Some((std::cmp::Reverse(eq.len()), i.id.get(), i, eq))
            })
            .min_by_key(|(len, id, ..)| (*len, *id));
        let Some((_, _, index, eq)) = best else {
            continue;
        };
        let (lower, upper) = take_range(rest, c);
        let index_cols = index.ordered_index_columns(def);
        let range = rizzdb_core::KeyRange::index(&index_cols, &eq, lower.as_ref(), upper.as_ref())?;
        let prefix = if eq.is_empty() {
            rizzdb_core::KeyRange::all()
        } else {
            rizzdb_core::KeyRange::index_prefix(&index_cols, &eq)?
        };
        // Phase 68 (ISS-0040): a wide range of a column table is read from the column (one
        // filtered scan, ~0.03 µs a row) rather than from the index (an entry and its row's
        // visibility, ~0.3 µs): past an eighth of the table in entries.
        let entries = match (
            reader.ordered_range_estimate(index.id, &range),
            reader.ordered_range_estimate(index.id, &prefix),
        ) {
            (Some(inside), Some(all)) if !def.columns[c.index()].nullable => {
                Some(inside.min(all.saturating_sub(inside)))
            }
            (inside, _) => inside,
        };
        if def.storage == TableStorage::Column
            && let (Some(entries), Some(rows)) = (entries, reader.table_rows_estimate(def.id))
            && entries.saturating_mul(8) > rows
        {
            let filter = rizzdb_core::ValueRange {
                column: c,
                lower: lower.clone(),
                upper: upper.clone(),
            };
            let columns: [ColumnId; 0] = [];
            let mut seqs: Vec<u64> = Vec::new();
            for batch in reader.table_columns(def.id, &columns, std::slice::from_ref(&filter))? {
                let batch = batch?;
                seqs.extend(batch.row_ids.iter().map(|id| id.sequence));
                crate::budget::check()?;
            }
            crate::budget::charge_checked(std::mem::size_of_val(seqs.as_slice()))?;
            let set = profile::timed(Phase::SetBuild, || Candidates::from_sorted(seqs));
            out.rows = Some(match out.rows.take() {
                Some(prev) => prev.and(&set),
                None => set,
            });
            continue;
        }
        let outside_fewer = !def.columns[c.index()].nullable
            && match (
                reader.ordered_range_estimate(index.id, &range),
                reader.ordered_range_estimate(index.id, &prefix),
            ) {
                (Some(inside), Some(all)) => inside.saturating_mul(2) > all,
                _ => false,
            };
        if outside_fewer {
            let mut not = Candidates::new();
            if !matches!(lower, Bound::Unbounded) {
                let below = rizzdb_core::KeyRange::index(
                    &index_cols,
                    &eq,
                    Bound::Unbounded,
                    flip(&lower).as_ref(),
                )?;
                not = not.or(&read(index, &below)?);
            }
            if !matches!(upper, Bound::Unbounded) {
                let above = rizzdb_core::KeyRange::index(
                    &index_cols,
                    &eq,
                    flip(&upper).as_ref(),
                    Bound::Unbounded,
                )?;
                not = not.or(&read(index, &above)?);
            }
            out.rows_not = Some(match out.rows_not.take() {
                Some(prev) => prev.or(&not),
                None => not,
            });
        } else {
            let set = read(index, &range)?;
            out.rows = Some(match out.rows.take() {
                Some(prev) => prev.and(&set),
                None => set,
            });
        }
    }
    Ok(out)
}

fn match_json_row_values(val: &Value, path: &str, values: &[Value]) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    let Ok(Some(sv)) = json_extract_scalar(j, path) else {
        return false;
    };
    values.iter().any(|target| {
        if sv == *target {
            return true;
        }
        match target {
            Value::Float64(_) => coerce_shredded_scalar(&sv, DataType::Float64) == *target,
            Value::Text(_) => coerce_shredded_scalar(&sv, DataType::Text) == *target,
            _ => false,
        }
    })
}

fn match_json_row_range(
    val: &Value,
    path: &str,
    target_type: DataType,
    range: &ValueRange,
) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    let Ok(extracted) = json_extract_typed(j, path, target_type) else {
        return false;
    };
    if extracted == Value::Null {
        return false;
    }
    let lo_ok = match &range.lower {
        Bound::Unbounded => true,
        Bound::Included(l) => extracted >= *l,
        Bound::Excluded(l) => extracted > *l,
    };
    if !lo_ok {
        return false;
    }
    match &range.upper {
        Bound::Unbounded => true,
        Bound::Included(u) => extracted <= *u,
        Bound::Excluded(u) => extracted < *u,
    }
}

/// Evaluates all JSON range + selection predicates on `plan` via live `JsonBitmap` indexes,
/// returning per-column `Candidates` and their intersection.
fn eval_json_by_col(
    reader: &impl Reader,
    plan: &FacetPlan,
    include_selections: bool,
) -> Result<BTreeMap<ColumnId, Candidates>> {
    let mut by_col: BTreeMap<ColumnId, Vec<JsonBitmapPred<'_>>> = BTreeMap::new();
    for (c, path, ty, range) in &plan.json_ranges {
        by_col.entry(*c).or_default().push(JsonBitmapPred::Range {
            path,
            target_type: *ty,
            range,
        });
    }
    if include_selections {
        for (c, path, values) in &plan.json_selections {
            by_col
                .entry(*c)
                .or_default()
                .push(JsonBitmapPred::Values { path, values });
        }
    }
    let mut out = BTreeMap::new();
    for (c, preds) in by_col {
        let idx = *plan
            .json_indexes
            .get(&c)
            .expect("json_indexed checked before calling eval_json_by_col");
        let set = reader.json_bitmap_eval(idx, &preds)?;
        out.insert(c, set);
    }
    Ok(out)
}

fn intersect_candidates(a: Option<Candidates>, b: Option<Candidates>) -> Option<Candidates> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.and(&y)),
        (x, y) => x.or(y),
    }
}

/// Executes `FacetPath::Bitmap` when `plan.has_json_facets()` is true (`ADR-0049`).
fn bitmap_json_counts(reader: &impl Reader, plan: &FacetPlan) -> Result<FacetCounts> {
    let json_by_col = eval_json_by_col(reader, plan, true)?;
    let mut json_all: Option<Candidates> = None;
    for set in json_by_col.values() {
        json_all = Some(match json_all {
            Some(prev) => prev.and(set),
            None => set.clone(),
        });
    }

    // 1. Scalar facet counts + `matched` (when scalar request is present).
    let mut result = if let Some(req) = &plan.request {
        let mut scalar_req = req.clone();
        scalar_req.rows = intersect_candidates(scalar_req.rows, json_all.clone());
        if plan.forced {
            reader.facet_counts_filtered(&scalar_req)?
        } else {
            reader.try_facet_counts_filtered(&scalar_req)?
        }
    } else {
        FacetCounts {
            matched: 0,
            columns: Vec::new(),
            json_columns: Vec::new(),
            bands: Vec::new(),
            rows_fetched: 0,
        }
    };

    // 2. Disjunctive JSON path counts (and `matched` when there was no scalar request).
    if plan.json_counts.is_empty() {
        if plan.request.is_none() {
            // Pure JSON filter/selection query with no counts: compute exact `matched`.
            let combined = intersect_candidates(plan.rows.clone(), json_all);
            result.matched = match (combined, &plan.rows_not) {
                (Some(mut c), Some(not)) => {
                    let mut bm = c.to_u32();
                    bm -= &not.to_u32();
                    c = Candidates::from_u32(&bm);
                    usize::try_from(c.len()).unwrap_or(usize::MAX)
                }
                (Some(c), None) => usize::try_from(c.len()).unwrap_or(usize::MAX),
                (None, _) => {
                    // Only possible if a JSON column was referenced without ranges/selections/counts.
                    0
                }
            };
        }
        return Ok(result);
    }

    // Compute exact scalar base rows (all scalar filters + ALL scalar selections + FTS/ordered ranges).
    let (scalar_base, scalar_base_not) = if plan.conds.is_empty() && plan.selections.is_empty() {
        (plan.rows.clone(), plan.rows_not.clone())
    } else {
        let req = plan
            .request
            .as_ref()
            .expect("scalar conditions imply a scalar request");
        let base_req = FacetRequest {
            table: plan.table,
            rows: plan.rows.clone(),
            rows_not: plan.rows_not.clone(),
            filters: req.filters.clone(),
            selections: req.selections.clone(),
            counts: Vec::new(),
        };
        match reader.try_facet_matched_rows(&base_req)? {
            Some(rows) => (Some(rows), None),
            None => {
                // Transaction has uncommitted writes on the table: evaluate exact counts from
                // scalar candidates overlaid with own writes.
                let batch = if plan.forced {
                    reader.facet_candidates(req, &plan.needed)?
                } else {
                    reader.try_facet_candidates(req, &plan.needed)?
                };
                crate::budget::charge_batch(&batch);
                crate::budget::check()?;
                return Ok(fetch_counts(plan, &batch));
            }
        }
    };

    // Group counted JSON paths by JSON column while preserving original output order.
    let mut counts_by_col: BTreeMap<ColumnId, Vec<(usize, String)>> = BTreeMap::new();
    for (idx, (c, path)) in plan.json_counts.iter().enumerate() {
        counts_by_col
            .entry(*c)
            .or_default()
            .push((idx, path.clone()));
    }

    let mut json_columns = vec![Vec::new(); plan.json_counts.len()];
    let mut single_col_matched: Option<usize> = None;
    for (col, entries) in &counts_by_col {
        let idx = *plan
            .json_indexes
            .get(col)
            .expect("json_indexed checked before calling bitmap_json_counts");
        let mut col_base = scalar_base.clone();
        for (other_col, other_set) in &json_by_col {
            if other_col != col {
                col_base = intersect_candidates(col_base, Some(other_set.clone()));
            }
        }
        let col_ranges: Vec<(String, DataType, ValueRange)> = plan
            .json_ranges
            .iter()
            .filter(|(c, ..)| c == col)
            .map(|(_, p, ty, r)| (p.clone(), *ty, r.clone()))
            .collect();
        let col_sels: Vec<(String, Vec<Value>)> = plan
            .json_selections
            .iter()
            .filter(|(c, ..)| c == col)
            .map(|(_, p, vs)| (p.clone(), vs.clone()))
            .collect();
        let col_paths: Vec<String> = entries.iter().map(|(_, p)| p.clone()).collect();
        let jres = reader.json_bitmap_facet_counts(
            idx,
            col_base.as_ref(),
            scalar_base_not.as_ref(),
            &col_ranges,
            &col_sels,
            &col_paths,
        )?;
        result.rows_fetched += jres.rows_fetched;
        if counts_by_col.len() == 1 {
            single_col_matched = Some(jres.matched);
        }
        for ((out_idx, _), vals) in entries.iter().zip(jres.columns) {
            json_columns[*out_idx] = vals;
        }
    }
    result.json_columns = json_columns;
    if plan.request.is_none() {
        if let Some(m) = single_col_matched {
            result.matched = m;
        } else {
            let mut bm = match intersect_candidates(scalar_base, json_all) {
                Some(c) => c.to_u32(),
                None => {
                    let first_idx = *plan.json_indexes.values().next().expect("at least one");
                    reader.json_bitmap_eval(first_idx, &[])?.to_u32()
                }
            };
            if let Some(not) = &scalar_base_not {
                bm -= &not.to_u32();
            }
            result.matched = usize::try_from(bm.len()).unwrap_or(usize::MAX);
        }
    }
    Ok(result)
}

/// The counts of the `Fetch` and `Scan` paths, folded batch by batch.
struct Counter<'p> {
    plan: &'p FacetPlan,
    matched: usize,
    columns: Vec<BTreeMap<Value, usize>>,
    json_columns: Vec<BTreeMap<Value, usize>>,
    rows: usize,
}

impl<'p> Counter<'p> {
    fn new(plan: &'p FacetPlan) -> Self {
        Self {
            plan,
            matched: 0,
            columns: vec![BTreeMap::new(); plan.counts.len()],
            json_columns: vec![BTreeMap::new(); plan.json_counts.len()],
            rows: 0,
        }
    }

    /// Folds a batch of `plan.needed`: the rows where the whole filter is `TRUE`, each counted
    /// in every column whose filters and other selections it meets (disjunctive).
    fn fold(&mut self, batch: &Batch) {
        let plan = self.plan;
        self.rows += batch.len();
        let layout = Layout(&plan.needed);
        let mut rows = select(plan.filter.as_ref(), batch, &layout);
        if let Some(set) = &plan.rows {
            rows.retain(|&r| set.contains(batch.row_ids[r].sequence));
        }
        if let Some(not) = &plan.rows_not {
            rows.retain(|&r| !not.contains(batch.row_ids[r].sequence));
        }
        if !plan.json_ranges.is_empty() {
            rows.retain(|&r| {
                plan.json_ranges.iter().all(|(c, path, ty, range)| {
                    let val = layout.column(batch, *c).get(r);
                    match_json_row_range(&val, path, *ty, range)
                })
            });
        }
        let selected: Vec<_> = plan
            .selections
            .iter()
            .map(|(c, values)| (*c, values, layout.column(batch, *c)))
            .collect();
        let counted: Vec<_> = plan
            .counts
            .iter()
            .map(|c| (*c, layout.column(batch, *c)))
            .collect();
        let json_selected: Vec<_> = plan
            .json_selections
            .iter()
            .map(|(c, path, values)| (*c, path.as_str(), values, layout.column(batch, *c)))
            .collect();
        let json_counted: Vec<_> = plan
            .json_counts
            .iter()
            .map(|(c, path)| (*c, path.as_str(), layout.column(batch, *c)))
            .collect();
        let mut meets = vec![false; selected.len()];
        let mut json_meets = vec![false; json_selected.len()];
        // Phase 24b: a column addressed by band is compared and counted by its band.
        for r in rows {
            for (m, (c, values, column)) in meets.iter_mut().zip(&selected) {
                *m = values.contains(&plan.code(*c, column.get(r)));
            }
            for (m, (_, path, values, column)) in json_meets.iter_mut().zip(&json_selected) {
                *m = match_json_row_values(&column.get(r), path, values);
            }
            let all_scalar = meets.iter().all(|m| *m);
            let all_json = json_meets.iter().all(|m| *m);
            if all_scalar && all_json {
                self.matched += 1;
            }
            if all_json {
                for (counts, (c, column)) in self.columns.iter_mut().zip(&counted) {
                    let meets_others = selected.iter().zip(&meets).all(|((s, ..), m)| *m || s == c);
                    if meets_others {
                        *counts.entry(plan.code(*c, column.get(r))).or_default() += 1;
                    }
                }
            }
            if all_scalar {
                for (counts, (c, path, column)) in self.json_columns.iter_mut().zip(&json_counted) {
                    let meets_others = json_selected
                        .iter()
                        .zip(&json_meets)
                        .all(|((sc, sp, ..), m)| *m || (sc == c && sp == path));
                    if meets_others
                        && let Value::Json(j) = column.get(r)
                        && let Ok(Some(sv)) = json_extract_scalar(&j, path)
                    {
                        *counts.entry(sv).or_default() += 1;
                    }
                }
            }
        }
    }

    fn finish(self) -> FacetCounts {
        FacetCounts {
            matched: self.matched,
            columns: self
                .columns
                .into_iter()
                .map(|c| c.into_iter().collect())
                .collect(),
            json_columns: self
                .json_columns
                .into_iter()
                .map(|c| c.into_iter().collect())
                .collect(),
            rows_fetched: self.rows,
            bands: self
                .plan
                .counts
                .iter()
                .map(|c| self.plan.bands(*c).cloned())
                .collect(),
        }
    }
}

fn scan_counts(reader: &impl Reader, plan: &FacetPlan) -> Result<FacetCounts> {
    let mut counter = Counter::new(plan);
    let stream = if plan.def.storage != TableStorage::Reference {
        reader.table_columns(plan.table, &plan.needed, &[])?
    } else {
        reader.rows(plan.table, &plan.needed)?
    };
    let _t = profile::timer(Phase::FacetCount);
    for batch in stream {
        counter.fold(&batch?);
    }
    Ok(counter.finish())
}

fn fetch_counts(plan: &FacetPlan, batch: &Batch) -> FacetCounts {
    let _t = profile::timer(Phase::FacetCount);
    let mut counter = Counter::new(plan);
    counter.fold(batch);
    counter.finish()
}

/// Answers a facet query (module docs): the counts and the path that answered them.
///
/// `FacetCounts::rows_fetched` is the engine's `|R − W|` on the `Bitmap` path, and the rows the
/// path read and evaluated on `Fetch` (the candidates) and `Scan` (every visible row).
///
/// # Errors
///
/// `UnknownColumnName` and the binding errors of the filter; `InvalidQuery` for a selection
/// value its column's type does not admit (for a column addressed by band: a band number
/// outside `0..=len`), a band selection or count on a column no index position bands (on every
/// path), two selections on one column, a forced `Bitmap` or
/// `Fetch` with a selection or counted column without a bitmap index, a forced `Bitmap` with
/// a filter conjunct no bitmap index answers, and the engine's request checks; on a forced
/// path, `NotCovered` after the engine's wait; the reads' errors.
pub fn facets(reader: &impl Reader, q: &FacetQuery) -> Result<(FacetCounts, FacetPath)> {
    let (counts, path) = facets_on_path(reader, q)?;
    profile::count(profile::Counter::FacetCandidates, counts.matched as u64);
    profile::count(
        profile::Counter::FacetValues,
        counts.columns.iter().map(|c| c.len() as u64).sum::<u64>()
            + counts
                .json_columns
                .iter()
                .map(|c| c.len() as u64)
                .sum::<u64>(),
    );
    Ok((counts, path))
}

fn facets_on_path(reader: &impl Reader, q: &FacetQuery) -> Result<(FacetCounts, FacetPath)> {
    let plan = profile::timed(Phase::Plan, || plan_facets(reader, q))?;
    let request = plan.request.as_ref();
    let not_covered = |e: &Error| matches!(e, Error::NotCovered { .. });
    match plan.path {
        FacetPath::Bitmap => {
            let counts = if plan.has_json_facets() {
                bitmap_json_counts(reader, &plan)
            } else {
                let r = request.expect("a request");
                if plan.forced {
                    reader.facet_counts_filtered(r)
                } else {
                    reader.try_facet_counts_filtered(r)
                }
            };
            match counts {
                Err(e) if !plan.forced && not_covered(&e) => {
                    Ok((scan_counts(reader, &plan)?, FacetPath::Scan))
                }
                counts => Ok((counts?, FacetPath::Bitmap)),
            }
        }
        FacetPath::Fetch => {
            let batch = if let Some(r) = request {
                // On Fetch, restrict candidates by JSON ranges (which apply to every count),
                // leaving JSON selections for disjunctive evaluation in `Counter::fold`.
                let mut fetch_req = r.clone();
                if plan.has_json_facets() && plan.json_indexed && !plan.json_ranges.is_empty() {
                    match eval_json_by_col(reader, &plan, false) {
                        Ok(by_col) => {
                            for set in by_col.values() {
                                fetch_req.rows =
                                    intersect_candidates(fetch_req.rows, Some(set.clone()));
                            }
                        }
                        Err(e) if !plan.forced && not_covered(&e) => {
                            return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                        }
                        Err(e) => return Err(e),
                    }
                }
                if plan.forced {
                    reader.facet_candidates(&fetch_req, &plan.needed)
                } else {
                    reader.try_facet_candidates(&fetch_req, &plan.needed)
                }
            } else {
                // Pure JSON query on Fetch: fetch candidate rows matching JSON ranges (or all live
                // rows from the JSON bitmap when no range exists) and evaluate disjunctive counts.
                let cand = if !plan.json_ranges.is_empty() {
                    let by_col = match eval_json_by_col(reader, &plan, false) {
                        Ok(m) => m,
                        Err(e) if !plan.forced && not_covered(&e) => {
                            return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                        }
                        Err(e) => return Err(e),
                    };
                    let mut acc = plan.rows.clone();
                    for set in by_col.values() {
                        acc = intersect_candidates(acc, Some(set.clone()));
                    }
                    acc
                } else if let Some(first_idx) = plan.json_indexes.values().next().copied() {
                    match reader.json_bitmap_eval(first_idx, &[]) {
                        Ok(live) => intersect_candidates(plan.rows.clone(), Some(live)),
                        Err(e) if !plan.forced && not_covered(&e) => {
                            return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    None
                };
                match cand {
                    Some(c) => {
                        let ids: Vec<RowId> = c
                            .iter()
                            .filter(|&seq| {
                                plan.rows_not.as_ref().is_none_or(|not| !not.contains(seq))
                            })
                            .map(RowId::new)
                            .collect();
                        reader.fetch_rows_columns(plan.table, &ids, &plan.needed)
                    }
                    None => return Ok((scan_counts(reader, &plan)?, FacetPath::Scan)),
                }
            };
            match batch {
                Err(e) if !plan.forced && not_covered(&e) => {
                    Ok((scan_counts(reader, &plan)?, FacetPath::Scan))
                }
                batch => {
                    let batch = batch?;
                    crate::budget::charge_batch(&batch);
                    crate::budget::check()?;
                    Ok((fetch_counts(&plan, &batch), FacetPath::Fetch))
                }
            }
        }
        FacetPath::Scan => Ok((scan_counts(reader, &plan)?, FacetPath::Scan)),
    }
}

/// Phase 63: the rows of a facet query, sorted and paged ([`facet_rows`]).
#[derive(Clone, Debug, PartialEq)]
pub struct FacetRows {
    /// Rows under the filter, every selection and the full-text match.
    pub total: usize,
    /// The page's rows, in order.
    pub row_ids: Vec<RowId>,
    /// The page's rows: the asked columns, in order.
    pub rows: ResultSet,
}

/// Phase 63: the rows a facet query selects — its filter, every selection (its counts and
/// path are ignored) and its full-text match ([`FacetQuery::matching`]) — sorted by
/// `order_by` (then `RowId`; with an empty `order_by` and a full-text match, by BM25
/// relevance), skipping `offset` and keeping at most `limit`, with `columns`.
///
/// The candidates are the bitmap request's rows (`Txn::facet_candidates`: the conditions a
/// bitmap index answers and the full-text match), read with the conditions' and the sort's
/// columns and evaluated; without a bitmap index, or on `NotCovered`, the table's scan. The
/// page's `columns` are then read for its rows only.
///
/// # Errors
///
/// As [`facets`], and `UnknownColumnName` for an unknown asked or sort column.
pub fn facet_rows(
    reader: &impl Reader,
    q: &FacetQuery,
    columns: &[&str],
    order_by: &[(&str, crate::Order)],
    offset: usize,
    limit: usize,
) -> Result<FacetRows> {
    facet_rows_inner(reader, q, columns, order_by, None, offset, limit)
}

/// Like [`facet_rows`], starting strictly after the sort-key tuple `after` (keyset pagination,
/// no `OFFSET`).
///
/// `after` must be either empty (same as `offset = 0`) or have the same length and column types
/// as `order_by`. The returned `total` is still the total row count matching `q` (independent of
/// `after`), while `rows` and `row_ids` hold up to `limit` rows strictly after `after` in
/// `order_by` order.
///
/// # Errors
///
/// As [`facet_rows`], plus `ArityMismatch` if `after` is non-empty with length different from
/// `order_by`, or `TypeMismatch` if a cursor value does not match its sort column's type.
pub fn facet_rows_after(
    reader: &impl Reader,
    q: &FacetQuery,
    columns: &[&str],
    order_by: &[(&str, crate::Order)],
    after: &[Value],
    limit: usize,
) -> Result<FacetRows> {
    if after.is_empty() {
        return facet_rows_inner(reader, q, columns, order_by, None, 0, limit);
    }
    if after.len() != order_by.len() {
        return Err(Error::ArityMismatch {
            expected: order_by.len(),
            actual: after.len(),
        });
    }
    facet_rows_inner(reader, q, columns, order_by, Some(after), 0, limit)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn facet_rows_inner(
    reader: &impl Reader,
    q: &FacetQuery,
    columns: &[&str],
    order_by: &[(&str, crate::Order)],
    after: Option<&[Value]>,
    offset: usize,
    limit: usize,
) -> Result<FacetRows> {
    let mut query = q.clone();
    query.counts.clear();
    query.json_counts.clear();
    query.force = None;
    let mut plan = profile::timed(Phase::Plan, || plan_facets(reader, &query))?;
    let mut json_applied_in_rows = !plan.has_json_facets();
    if plan.has_json_facets() && plan.json_indexed {
        match eval_json_by_col(reader, &plan, true) {
            Ok(by_col) => {
                for set in by_col.values() {
                    plan.rows = intersect_candidates(plan.rows.take(), Some(set.clone()));
                }
                if let Some(req) = &mut plan.request {
                    req.rows.clone_from(&plan.rows);
                }
                json_applied_in_rows = true;
            }
            Err(Error::NotCovered { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    let column = |name: &str| {
        plan.def
            .live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: name.to_owned(),
            })
    };
    let out = columns
        .iter()
        .map(|c| column(c))
        .collect::<Result<Vec<_>>>()?;
    let keys = order_by
        .iter()
        .map(|(c, o)| Ok((column(c)?, *o)))
        .collect::<Result<Vec<_>>>()?;
    if let Some(cursor) = after {
        for (v, &(c, _)) in cursor.iter().zip(&keys) {
            let col_def = &plan.def.columns[c.index()];
            if matches!(v, Value::Null) {
                if !col_def.nullable {
                    return Err(Error::NullViolation { column: c });
                }
            } else if !col_def.data_type.admits(v) {
                return Err(Error::TypeMismatch { column: c });
            }
        }
    }
    let mut needed = plan.needed.clone();
    needed.extend(keys.iter().map(|(c, _)| *c));
    needed.sort_unstable();
    needed.dedup();
    let request = plan.request.clone().or_else(|| {
        let rows = plan.rows.clone()?;
        rows_request(reader, &plan, rows)
    });

    // Choose the lowest-memory collection strategy for the requested sort and page window:
    // - BM25 (full-text match with no explicit order_by): collect visible matching RowIds directly
    //   into a RoaringBitmap and call `fts_rank` (no sort, no Vec<Vec<Value>>, no throwaway
    //   Projection::Rows fetch).
    // - Bounded sorted page (`offset + limit <= TOP_K_LIMIT`): keep a bounded max-heap of size
    //   `offset + limit` (O(K) memory, O(N log K) time).
    // - Unbounded / deep sorted page: collect into a Vec while charging QueryMemoryPool
    //   incrementally per batch (including Value heap bytes).
    const FACET_TOP_K_MAX: usize = 4_096;
    let layout = Layout(&needed);
    let take_n = offset.saturating_add(limit);
    let mut total = 0usize;

    // Phase 68 (ISS-0040): when the engine request is the whole query, its rows as a set (no row
    // read), and the page from the set: BM25 within it, or the sort column's ordered index
    // walked within it, or the rows' sort columns alone.
    let whole = if json_applied_in_rows {
        match (&plan.request, &request) {
            (Some(r), _) if plan.residual.is_none() => Some(r),
            (None, Some(r)) if plan.filter.is_none() && plan.selections.is_empty() => Some(r),
            _ => None,
        }
    } else {
        None
    };
    let matched = match whole.map(|r| reader.try_facet_matched_rows(r)) {
        Some(Ok(set)) => set,
        Some(Err(Error::NotCovered { .. })) | None => None,
        Some(Err(e)) => return Err(e),
    };

    // Phase 67: choosing the page is the sort (the reads inside have their own phases).
    let sort_timer = profile::timer(Phase::Sort);
    let page: Vec<RowId> = if let Some(set) = &matched {
        total = usize::try_from(set.len()).unwrap_or(usize::MAX);
        let whole = whole.expect("the set's request");
        page_of_set(reader, q, &plan, whole, &keys, set, after, (offset, limit))?
    } else if let Some((index, text)) = &q.text
        && keys.is_empty()
    {
        let mut within = rizzdb_txn::RoaringBitmap::new();
        for batch in candidate_batches(reader, &plan, request.as_ref(), &needed)? {
            let batch = batch?;
            for r in plan_select(&plan, &batch, &layout) {
                total += 1;
                if let Ok(doc) = u32::try_from(batch.row_ids[r].sequence) {
                    within.insert(doc);
                }
            }
            crate::budget::check()?;
        }
        if total == 0 || limit == 0 || offset >= total {
            Vec::new()
        } else {
            reader
                .fts_rank(index, text, Some(&within), take_n)?
                .into_iter()
                .skip(offset)
                .take(limit)
                .collect()
        }
    } else if take_n == 0 {
        for batch in candidate_batches(reader, &plan, request.as_ref(), &needed)? {
            let batch = batch?;
            total += plan_select(&plan, &batch, &layout).len();
            crate::budget::check()?;
        }
        Vec::new()
    } else if take_n <= FACET_TOP_K_MAX {
        let orders: std::sync::Arc<[crate::Order]> = keys.iter().map(|(_, o)| *o).collect();
        let mut heap: std::collections::BinaryHeap<FacetSortItem> =
            std::collections::BinaryHeap::with_capacity(take_n.min(256));
        for batch in candidate_batches(reader, &plan, request.as_ref(), &needed)? {
            let batch = batch?;
            for r in plan_select(&plan, &batch, &layout) {
                total += 1;
                let key: Vec<Value> = keys
                    .iter()
                    .map(|(c, _)| layout.column(&batch, *c).get(r))
                    .collect();
                if let Some(cursor) = after
                    && !is_strictly_after(&key, cursor, &keys)
                {
                    continue;
                }
                let cand = FacetSortItem {
                    key,
                    id: batch.row_ids[r],
                    orders: std::sync::Arc::clone(&orders),
                };
                if heap.len() < take_n {
                    heap.push(cand);
                } else if let Some(worst) = heap.peek()
                    && cand < *worst
                {
                    let _ = heap.pop();
                    heap.push(cand);
                }
            }
            crate::budget::check()?;
        }
        if crate::budget::metered() && !heap.is_empty() {
            let bytes: usize = heap
                .iter()
                .map(|it| {
                    std::mem::size_of::<FacetSortItem>()
                        + it.key.iter().map(crate::budget::value_bytes).sum::<usize>()
                })
                .sum();
            crate::budget::charge_checked(bytes)?;
        }
        heap.into_sorted_vec()
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|it| it.id)
            .collect()
    } else {
        let mut selected: Vec<(Vec<Value>, RowId)> = Vec::new();
        let metered = crate::budget::metered();
        for batch in candidate_batches(reader, &plan, request.as_ref(), &needed)? {
            let batch = batch?;
            let mut batch_bytes = 0usize;
            for r in plan_select(&plan, &batch, &layout) {
                total += 1;
                let key: Vec<Value> = keys
                    .iter()
                    .map(|(c, _)| layout.column(&batch, *c).get(r))
                    .collect();
                if let Some(cursor) = after
                    && !is_strictly_after(&key, cursor, &keys)
                {
                    continue;
                }
                if metered {
                    batch_bytes += std::mem::size_of::<(Vec<Value>, RowId)>()
                        + key.iter().map(crate::budget::value_bytes).sum::<usize>();
                }
                selected.push((key, batch.row_ids[r]));
            }
            if metered && batch_bytes > 0 {
                crate::budget::charge_checked(batch_bytes)?;
            } else {
                crate::budget::check()?;
            }
        }
        selected.sort_by(|(a, ra), (b, rb)| cmp_sort_keys(a, *ra, b, *rb, &keys));
        selected
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, id)| id)
            .collect()
    };
    if matched.is_none() {
        profile::count(profile::Counter::SortRows, total as u64);
    }
    drop(sort_timer);

    // The page's columns, read directly for its rows only (no bitmap index required, never a
    // full-table scan fallback).
    let schema: Vec<(String, rizzdb_core::DataType)> = out
        .iter()
        .map(|c| {
            let col = &plan.def.columns[c.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();
    let mut cols: Vec<rizzdb_core::Column> = schema
        .iter()
        .map(|(_, t)| rizzdb_core::Column::with_capacity(*t, page.len()))
        .collect();
    if !page.is_empty() && !out.is_empty() {
        let mut fetched_cols = out.clone();
        fetched_cols.sort_unstable();
        fetched_cols.dedup();
        let fetched = reader.fetch_rows_columns(plan.table, &page, &fetched_cols)?;
        crate::budget::charge_batch(&fetched);
        crate::budget::check()?;
        let mut by_id: BTreeMap<RowId, usize> = BTreeMap::new();
        for (r, id) in fetched.row_ids.iter().enumerate() {
            by_id.insert(*id, r);
        }
        let fetched_layout = Layout(&fetched_cols);
        for id in &page {
            let Some(&r) = by_id.get(id) else {
                continue;
            };
            for (dst, c) in cols.iter_mut().zip(&out) {
                dst.push_from(fetched_layout.column(&fetched, *c), r);
            }
        }
    }
    let rows = if cols.first().is_some_and(|c| !c.is_empty()) {
        ResultSet::new(schema, vec![rizzdb_core::ResultBatch::new(cols)])
    } else {
        ResultSet::new(schema, Vec::new())
    };
    Ok(FacetRows {
        total,
        row_ids: page,
        rows,
    })
}

/// Returns `true` when `row` lies strictly after `cursor` under `keys`'s ordering.
fn is_strictly_after(row: &[Value], cursor: &[Value], keys: &[(ColumnId, crate::Order)]) -> bool {
    for ((v, c), (_, o)) in row.iter().zip(cursor).zip(keys) {
        let ord = v.cmp(c);
        let ord = if *o == crate::Order::Desc {
            ord.reverse()
        } else {
            ord
        };
        if ord.is_ne() {
            return ord.is_gt();
        }
    }
    false
}

/// Phase 68: the most rows a sorted page may skip and keep for the ordered-index walk.
const WALK_PAGE_MAX: usize = 4_096;

/// Phase 68 (ISS-0040): the page `(offset, limit)` (or keyset slice strictly after `after`) of
/// the rows `set` (the query's rows, exact), ordered by `keys` then `RowId`; without keys, by
/// BM25 relevance for a full-text query, else by `RowId`.
#[allow(clippy::too_many_arguments)]
fn page_of_set(
    reader: &impl Reader,
    q: &FacetQuery,
    plan: &FacetPlan,
    whole: &FacetRequest,
    keys: &[(ColumnId, crate::Order)],
    set: &Candidates,
    after: Option<&[Value]>,
    (offset, limit): (usize, usize),
) -> Result<Vec<RowId>> {
    let take_n = offset.saturating_add(limit);
    let total = usize::try_from(set.len()).unwrap_or(usize::MAX);
    if limit == 0 || offset >= total {
        return Ok(Vec::new());
    }
    if keys.is_empty() {
        return Ok(match &q.text {
            Some((index, text)) => reader
                .fts_rank(index, text, Some(&set.to_u32()), take_n)?
                .into_iter()
                .skip(offset)
                .take(limit)
                .collect(),
            None => set
                .iter()
                .skip(offset)
                .take(limit)
                .map(RowId::new)
                .collect(),
        });
    }
    if let Some(page) = page_by_values(reader, plan, whole, keys, after, offset, limit)? {
        return Ok(page);
    }
    if let Some(ids) = walk_pk_sorted(reader, plan, keys, set, after, take_n)? {
        return Ok(ids.into_iter().skip(offset).take(limit).collect());
    }
    let by_keys = |a: &(Vec<Value>, RowId), b: &(Vec<Value>, RowId)| {
        cmp_sort_keys(&a.0, a.1, &b.0, b.1, keys)
    };
    if let Some(mut entries) = walk_sorted(reader, plan, whole, keys, set, after, take_n)? {
        profile::count(profile::Counter::SortRows, entries.len() as u64);
        entries.sort_by(by_keys);
        return Ok(entries
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, id)| id)
            .collect());
    }
    page_of_candidates_by_columns(reader, plan, keys, set, after, offset, limit)
}

/// Selects the page `(offset, limit)` (or keyset slice strictly after `after`) of `set` ordered
/// by `keys` then `RowId` by fetching only the `keys` columns for the rows in `set`.
fn page_of_candidates_by_columns(
    reader: &impl Reader,
    plan: &FacetPlan,
    keys: &[(ColumnId, crate::Order)],
    set: &Candidates,
    after: Option<&[Value]>,
    offset: usize,
    limit: usize,
) -> Result<Vec<RowId>> {
    let take_n = offset.saturating_add(limit);
    if limit == 0 || set.is_empty() {
        return Ok(Vec::new());
    }
    let mut columns: Vec<ColumnId> = keys.iter().map(|(c, _)| *c).collect();
    columns.sort_unstable();
    columns.dedup();
    let ids: Vec<RowId> = set.iter().map(RowId::new).collect();
    let batch = reader.fetch_rows_columns(plan.table, &ids, &columns)?;
    crate::budget::charge_batch(&batch);
    crate::budget::check()?;
    let layout = Layout(&columns);
    // The rows by position: a comparison reads the sort columns in place (no key per row).
    // A sort column of integers without NULLs compares its stored values (their order is
    // the values').
    let ints: Vec<Option<&[i64]>> = keys
        .iter()
        .map(|(c, _)| {
            let column = layout.column(&batch, *c);
            match column.data() {
                rizzdb_core::ColumnVec::Int64(v) if column.validity().iter().all(|x| *x) => {
                    Some(v.as_slice())
                }
                _ => None,
            }
        })
        .collect();
    let by_position = |a: &u32, b: &u32| {
        let (a, b) = (*a as usize, *b as usize);
        for ((c, o), ints) in keys.iter().zip(&ints) {
            let ord = match ints {
                Some(v) => v[a].cmp(&v[b]),
                None => {
                    let column = layout.column(&batch, *c);
                    column.get(a).cmp(&column.get(b))
                }
            };
            let ord = if *o == crate::Order::Desc {
                ord.reverse()
            } else {
                ord
            };
            if ord.is_ne() {
                return ord;
            }
        }
        batch.row_ids[a].cmp(&batch.row_ids[b])
    };
    let row_is_after = |r: usize, cursor: &[Value]| -> bool {
        for (((c, o), ints), cur) in keys.iter().zip(&ints).zip(cursor) {
            let ord = match (ints, cur) {
                (Some(v), Value::Int64(cv)) => v[r].cmp(cv),
                _ => layout.column(&batch, *c).get(r).cmp(cur),
            };
            let ord = if *o == crate::Order::Desc {
                ord.reverse()
            } else {
                ord
            };
            if ord.is_ne() {
                return ord.is_gt();
            }
        }
        false
    };
    // The first `take_n` rows in one pass: a buffer of at most `2 · take_n` rows, cut to the
    // best `take_n` when full; a row after the kept `take_n`-th is passed over with one
    // comparison.
    let n = u32::try_from(batch.row_ids.len()).expect("a batch's rows");
    profile::count(profile::Counter::SortRows, u64::from(n));
    let cap = take_n.saturating_mul(2).min(n as usize);
    let mut rows: Vec<u32> = Vec::with_capacity(cap);
    crate::budget::charge_checked(cap * std::mem::size_of::<u32>())?;
    let mut worst: Option<u32> = None;
    for r in 0..n {
        if let Some(cursor) = after
            && !row_is_after(r as usize, cursor)
        {
            continue;
        }
        if let Some(w) = worst
            && by_position(&r, &w).is_gt()
        {
            continue;
        }
        rows.push(r);
        if rows.len() == cap && take_n < n as usize {
            rows.select_nth_unstable_by(take_n - 1, by_position);
            rows.truncate(take_n);
            worst = Some(rows[take_n - 1]);
        }
    }
    rows.sort_by(by_position);
    Ok(rows
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|r| batch.row_ids[r as usize])
        .collect())
}

/// Phase 68: the most values of the sort column a page may span for [`page_by_values`].
const PAGE_VALUES_MAX: usize = 64;

/// Phase 68 (ISS-0040): the page of `whole`'s rows whose leading sort column `keys[0]` has a
/// bitmap index and no condition in the query: the column's counts under `whole` identify the
/// exact value buckets the page spans, and each spanning bucket is resolved in `RowId` order (when
/// `keys.len() == 1`) or ordered by `keys[1..]` via PK walk, ordered-index walk, or bucket-only
/// column sort. `None` when `keys[0]` is not eligible, the page spans more than
/// [`PAGE_VALUES_MAX`] values, or an index does not cover the snapshot.
#[allow(clippy::too_many_arguments)]
fn page_by_values(
    reader: &impl Reader,
    plan: &FacetPlan,
    whole: &FacetRequest,
    keys: &[(ColumnId, crate::Order)],
    after: Option<&[Value]>,
    offset: usize,
    limit: usize,
) -> Result<Option<Vec<RowId>>> {
    let Some(&(c, order)) = keys.first() else {
        return Ok(None);
    };
    let tail = &keys[1..];
    if plan.def.columns[c.index()].data_type == rizzdb_core::DataType::Float64 {
        return Ok(None);
    }
    // A condition on the column (a selection, a filter conjunct, a range) reads it.
    if plan.needed.contains(&c) || plan.banded.contains_key(&c) {
        return Ok(None);
    }
    let indexes = reader.indexes_of(plan.table);
    let Some((index, position)) = bitmap_index_on(&plan.def, &indexes, c) else {
        return Ok(None);
    };
    let at = IndexColumn::new(index.id, position);
    let not_covered = |e: Error| match e {
        Error::NotCovered { .. } => Ok(None),
        e => Err(e),
    };
    let mut counted = whole.clone();
    counted.counts = vec![at];
    let counts = match reader.try_facet_counts_filtered(&counted) {
        Ok(counts) => counts,
        Err(e) => return not_covered(e),
    };
    let mut values = counts.columns.into_iter().next().unwrap_or_default();
    if order == crate::Order::Desc {
        values.reverse();
    }
    if let Some(cursor) = after {
        let lead_after = &cursor[0];
        let tail_after = &cursor[1..];
        let mut page = Vec::with_capacity(limit.min(1024));
        let mut visited = 0usize;
        for (value, _n) in values {
            if page.len() >= limit {
                break;
            }
            let ord = value.cmp(lead_after);
            let ord = if order == crate::Order::Desc {
                ord.reverse()
            } else {
                ord
            };
            let bucket_after = match ord {
                std::cmp::Ordering::Less => continue,
                std::cmp::Ordering::Equal if tail.is_empty() => continue,
                std::cmp::Ordering::Equal => Some(tail_after),
                std::cmp::Ordering::Greater => None,
            };
            visited += 1;
            if visited > PAGE_VALUES_MAX {
                return Ok(None);
            }
            let left = limit - page.len();
            let mut of_value = whole.clone();
            of_value.counts.clear();
            of_value
                .filters
                .push(FacetSelect::new(at.index, at.position, vec![value]));
            let rows = match reader.try_facet_matched_rows(&of_value) {
                Ok(Some(rows)) => rows,
                Ok(None) => return Ok(None),
                Err(e) => return not_covered(e),
            };
            if tail.is_empty() {
                page.extend(rows.iter().take(left).map(RowId::new));
            } else if let Some(ids) = walk_pk_sorted(reader, plan, tail, &rows, bucket_after, left)?
            {
                page.extend(ids.into_iter().take(left));
            } else if let Some(mut entries) =
                walk_sorted(reader, plan, &of_value, tail, &rows, bucket_after, left)?
            {
                let by_tail = |a: &(Vec<Value>, RowId), b: &(Vec<Value>, RowId)| {
                    cmp_sort_keys(&a.0, a.1, &b.0, b.1, tail)
                };
                profile::count(profile::Counter::SortRows, entries.len() as u64);
                entries.sort_by(by_tail);
                page.extend(entries.into_iter().take(left).map(|(_, id)| id));
            } else {
                page.extend(page_of_candidates_by_columns(
                    reader,
                    plan,
                    tail,
                    &rows,
                    bucket_after,
                    0,
                    left,
                )?);
            }
            crate::budget::check()?;
        }
        return Ok(Some(page));
    }

    // The values the page spans, each with the rows to skip and to keep of it.
    let mut spans: Vec<(Value, usize, usize)> = Vec::new();
    let (mut before, mut left) = (0usize, limit);
    for (value, n) in values {
        if left == 0 {
            break;
        }
        let skip = offset.saturating_sub(before).min(n);
        let keep = (n - skip).min(left);
        if keep > 0 {
            spans.push((value, skip, keep));
            left -= keep;
        }
        before += n;
    }
    if spans.len() > PAGE_VALUES_MAX {
        return Ok(None);
    }
    let mut page = Vec::with_capacity(limit.min(1024));
    for (value, skip, keep) in spans {
        let mut of_value = whole.clone();
        of_value.counts.clear();
        of_value
            .filters
            .push(FacetSelect::new(at.index, at.position, vec![value]));
        let rows = match reader.try_facet_matched_rows(&of_value) {
            Ok(Some(rows)) => rows,
            Ok(None) => return Ok(None),
            Err(e) => return not_covered(e),
        };
        if tail.is_empty() {
            page.extend(rows.iter().skip(skip).take(keep).map(RowId::new));
        } else {
            let bucket_take = skip.saturating_add(keep);
            if let Some(ids) = walk_pk_sorted(reader, plan, tail, &rows, None, bucket_take)? {
                page.extend(ids.into_iter().skip(skip).take(keep));
            } else if let Some(mut entries) =
                walk_sorted(reader, plan, &of_value, tail, &rows, None, bucket_take)?
            {
                let by_tail = |a: &(Vec<Value>, RowId), b: &(Vec<Value>, RowId)| {
                    cmp_sort_keys(&a.0, a.1, &b.0, b.1, tail)
                };
                profile::count(profile::Counter::SortRows, entries.len() as u64);
                entries.sort_by(by_tail);
                page.extend(entries.into_iter().skip(skip).take(keep).map(|(_, id)| id));
            } else {
                page.extend(page_of_candidates_by_columns(
                    reader, plan, tail, &rows, None, skip, keep,
                )?);
            }
        }
        crate::budget::check()?;
    }
    Ok(Some(page))
}

/// Walks the primary-key tree in ASC or DESC order filtered by `set` when `keys` starts with all
/// primary-key columns in one direction (non-`Float64`) and `set` is dense enough for an early-stop
/// key-tree walk to beat reading `keys` columns for every row in `set`.
fn walk_pk_sorted(
    reader: &impl Reader,
    plan: &FacetPlan,
    keys: &[(ColumnId, crate::Order)],
    set: &Candidates,
    after: Option<&[Value]>,
    take_n: usize,
) -> Result<Option<Vec<RowId>>> {
    let pk = &plan.def.primary_key;
    if take_n > WALK_PAGE_MAX || pk.is_empty() || keys.len() < pk.len() {
        return Ok(None);
    }
    if after.is_some() && keys.len() != pk.len() {
        return Ok(None);
    }
    let dir = keys[0].1;
    let matches_pk = pk.iter().zip(keys.iter()).all(|(&pk_col, &(c, o))| {
        c == pk_col
            && o == dir
            && plan.def.columns[pk_col.index()].data_type != rizzdb_core::DataType::Float64
    });
    if !matches_pk {
        return Ok(None);
    }
    let desc = dir == crate::Order::Desc;
    let range = if let Some(cursor) = after {
        if cursor.iter().any(|v| matches!(v, Value::Null)) {
            return Ok(None);
        }
        let built = if desc {
            rizzdb_core::KeyRange::from_values(
                &plan.def,
                std::ops::Bound::Unbounded,
                std::ops::Bound::Excluded(cursor),
            )
        } else {
            rizzdb_core::KeyRange::from_values(
                &plan.def,
                std::ops::Bound::Excluded(cursor),
                std::ops::Bound::Unbounded,
            )
        };
        let Ok(r) = built else {
            return Ok(None);
        };
        if r.is_empty() {
            return Ok(Some(Vec::new()));
        }
        Some(r)
    } else {
        None
    };
    let Some(rows) = reader.table_rows_estimate(plan.table) else {
        return Ok(None);
    };
    let (n, kept) = (take_n as u64, set.len());
    let expected = n.saturating_mul(rows) / kept.max(1);
    if expected.saturating_mul(16) > kept {
        return Ok(None);
    }
    let bound = usize::try_from(
        expected
            .saturating_mul(4)
            .max(4_096)
            .min((kept / 8).max(4_096)),
    )
    .unwrap_or(usize::MAX);
    let res = match &range {
        Some(r) => reader.key_entries_within_range(plan.table, r, desc, take_n, set, bound),
        None => reader.key_entries_within(plan.table, desc, take_n, set, bound),
    };
    match res {
        Ok(Some(ids)) => Ok(Some(ids)),
        Ok(None) | Err(Error::NotCovered { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Phase 68 (ISS-0040): the first `take_n` rows of `set` in the order of `keys`, with their ties,
/// from an ordered index that starts with any single-value equality prefix pinned in `whole`
/// followed by `keys`: each row's sort values and id, unsorted within ties. `None` when no index
/// fits, when the set is too sparse for a walk to pay, or when the walk ran past its bound.
fn walk_sorted(
    reader: &impl Reader,
    plan: &FacetPlan,
    whole: &FacetRequest,
    keys: &[(ColumnId, crate::Order)],
    set: &Candidates,
    after: Option<&[Value]>,
    take_n: usize,
) -> Result<Option<rizzdb_txn::IndexEntries>> {
    if take_n > WALK_PAGE_MAX || keys.is_empty() {
        return Ok(None);
    }
    if let Some(cursor) = after
        && cursor.iter().any(|v| matches!(v, Value::Null))
    {
        return Ok(None);
    }
    let plain = keys.iter().all(|(c, _)| {
        let column = &plan.def.columns[c.index()];
        !column.nullable && column.data_type != rizzdb_core::DataType::Float64
    });
    if !plain {
        return Ok(None);
    }
    let Some(table_rows) = reader.table_rows_estimate(plan.table) else {
        return Ok(None);
    };
    let indexes = reader.indexes_of(plan.table);
    let mut pinned_eq: BTreeMap<ColumnId, Value> = BTreeMap::new();
    for sel in whole.filters.iter().chain(&whole.selections) {
        if sel.values.len() != 1 || sel.values[0] == Value::Null {
            continue;
        }
        let Some(idx) = indexes.iter().find(|i| i.id == sel.index) else {
            continue;
        };
        let Some(bcol) = idx.bitmap_positions().get(usize::from(sel.position)) else {
            continue;
        };
        if bcol.bands.is_some() {
            continue;
        }
        if plan.def.columns[bcol.column.index()].data_type == rizzdb_core::DataType::Float64 {
            continue;
        }
        pinned_eq
            .entry(bcol.column)
            .or_insert_with(|| sel.values[0].clone());
    }

    let mut best: Option<(
        u64,
        rizzdb_core::IndexDef,
        bool,
        rizzdb_core::KeyRange,
        usize,
    )> = None;
    for i in indexes {
        if !i.is_ordered() || !reader.index_readable(i.id) {
            continue;
        }
        let cols = i.ordered_columns();
        let mut eq = Vec::new();
        for c in cols {
            match pinned_eq.get(c) {
                Some(v) => eq.push(v.clone()),
                None => break,
            }
        }
        // Try matching after the longest pinned equality prefix first, then fallback to prefix 0.
        let candidates = if eq.is_empty() {
            [0usize, 0usize]
        } else {
            [eq.len(), 0usize]
        };
        let mut chosen = None;
        for &m in &candidates {
            if let Some(reverse) = crate::plan::match_ordered_direction(&i, m, keys) {
                chosen = Some((m, reverse));
                break;
            }
            if m == 0 {
                break;
            }
        }
        let Some((m, reverse)) = chosen else {
            continue;
        };
        let range = if let Some(cursor) = after {
            let index_cols = i.ordered_index_columns(&plan.def);
            match rizzdb_core::KeyRange::index_tuple(&index_cols, &eq[..m], cursor, !reverse, false)
            {
                Ok(r) => r,
                Err(_) => continue,
            }
        } else if m > 0 {
            let index_cols = i.ordered_index_columns(&plan.def);
            match rizzdb_core::KeyRange::index_prefix(&index_cols, &eq[..m]) {
                Ok(r) => r,
                Err(_) => continue,
            }
        } else {
            rizzdb_core::KeyRange::all()
        };
        if range.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let est_rows = if m > 0 || after.is_some() {
            reader
                .ordered_range_estimate(i.id, &range)
                .map_or(table_rows, |e| e.min(table_rows))
        } else {
            table_rows
        };
        if best.as_ref().is_none_or(|(b, _, _, _, _)| est_rows < *b) {
            best = Some((est_rows, i, reverse, range, m));
        }
    }
    let Some((range_rows, index, reverse, range, eq_m)) = best else {
        return Ok(None);
    };
    let (n, kept) = (take_n as u64, set.len());
    let expected = n.saturating_mul(range_rows) / kept.max(1);
    if expected.saturating_mul(16) > kept {
        return Ok(None);
    }
    // The rows kept may all lie late in the order (headphones are not the dearest products):
    // the walk stops after four times the entries a uniform spread needs (at least 4,096, at
    // most an eighth of the set's size), so a walk that fails costs a fraction of reading the
    // set's sort column, which follows (measured warm: an entry ~0.3 µs, a row's column
    // ~0.06 µs).
    let bound = usize::try_from(
        expected
            .saturating_mul(4)
            .max(4_096)
            .min((kept / 8).max(4_096)),
    )
    .unwrap_or(usize::MAX);
    let walk = reader.index_entries_within_range(
        index.id,
        &range,
        reverse,
        take_n,
        eq_m + keys.len(),
        set,
        bound,
    );
    match walk {
        Ok(Some(entries)) => Ok(Some(
            entries
                .into_iter()
                .map(|(tuple, id)| (tuple[eq_m..eq_m + keys.len()].to_vec(), id))
                .collect(),
        )),
        Ok(None) | Err(Error::NotCovered { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

fn cmp_sort_keys(
    a: &[Value],
    ra: RowId,
    b: &[Value],
    rb: RowId,
    keys: &[(ColumnId, crate::Order)],
) -> std::cmp::Ordering {
    for ((x, y), (_, o)) in a.iter().zip(b).zip(keys) {
        let ord = x.cmp(y);
        let ord = if *o == crate::Order::Desc {
            ord.reverse()
        } else {
            ord
        };
        if ord.is_ne() {
            return ord;
        }
    }
    ra.cmp(&rb)
}

#[derive(Clone, Eq, PartialEq)]
struct FacetSortItem {
    key: Vec<Value>,
    id: RowId,
    orders: std::sync::Arc<[crate::Order]>,
}

impl Ord for FacetSortItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        for ((x, y), o) in self.key.iter().zip(&other.key).zip(self.orders.iter()) {
            let ord = x.cmp(y);
            let ord = if *o == crate::Order::Desc {
                ord.reverse()
            } else {
                ord
            };
            if ord.is_ne() {
                return ord;
            }
        }
        self.id.cmp(&other.id)
    }
}

impl PartialOrd for FacetSortItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The rows of `batch` the plan selects: the filter, every selection and the full-text match.
fn plan_select(plan: &FacetPlan, batch: &Batch, layout: &Layout<'_>) -> Vec<usize> {
    let mut rows = select(plan.filter.as_ref(), batch, layout);
    if let Some(set) = &plan.rows {
        rows.retain(|&r| set.contains(batch.row_ids[r].sequence));
    }
    if let Some(not) = &plan.rows_not {
        rows.retain(|&r| !not.contains(batch.row_ids[r].sequence));
    }
    rows.retain(|&r| {
        plan.selections
            .iter()
            .all(|(c, values)| values.contains(&plan.code(*c, layout.column(batch, *c).get(r))))
            && plan.json_ranges.iter().all(|(c, path, ty, range)| {
                match_json_row_range(&layout.column(batch, *c).get(r), path, *ty, range)
            })
            && plan.json_selections.iter().all(|(c, path, values)| {
                match_json_row_values(&layout.column(batch, *c).get(r), path, values)
            })
    });
    rows
}

/// A bitmap request for the rows `rows` of the plan's table alone: the lowest position of its
/// first bitmap index counted, so the engine captures a root (`None`: no bitmap index).
fn rows_request(reader: &impl Reader, plan: &FacetPlan, rows: Candidates) -> Option<FacetRequest> {
    let index = reader
        .indexes_of(plan.table)
        .into_iter()
        .find(|i| !i.bitmap_positions().is_empty())?;
    Some(FacetRequest {
        table: plan.table,
        rows: Some(rows),
        rows_not: None,
        filters: Vec::new(),
        selections: Vec::new(),
        counts: vec![IndexColumn::new(index.id, 0)],
    })
}

type BatchIter<'r> = Box<dyn Iterator<Item = Result<Batch>> + 'r>;

/// The candidate batches of `columns`: the request's candidates, or the table's scan.
fn candidate_batches<'r>(
    reader: &'r impl Reader,
    plan: &FacetPlan,
    request: Option<&FacetRequest>,
    columns: &'r [ColumnId],
) -> Result<BatchIter<'r>> {
    if let Some(r) = request {
        match reader.try_facet_candidates(r, columns) {
            Ok(batch) => {
                // Phase 64 (ISS-0037): the candidates are one batch, held whole.
                crate::budget::charge_batch(&batch);
                crate::budget::check()?;
                return Ok(Box::new(std::iter::once(Ok(batch))));
            }
            Err(Error::NotCovered { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    if plan.def.storage != TableStorage::Reference {
        reader.table_columns(plan.table, columns, &[])
    } else {
        reader.rows(plan.table, columns)
    }
}

/// The path a facet query would take and what it evaluates, one part per line:
///
/// ```text
/// Facets <Bitmap|Fetch|Scan> <table> counts=[<columns>][ est=<candidates>][ (forced)]
///   Conditions <position> in (<values>) ∧ …  (Bitmap and Fetch)
///   Selections <column>[ bands] in (<values>) ∧ …
///   Positions <position>, …                   (Bitmap and Fetch, when one is not a plain index)
///   Bands <position>, …                       (Scan: where the band columns' bounds come from)
///   Filter <expression>                       (Fetch: the residual; Scan: the filter)
/// ```
///
/// Phase 24b: a counted column addressed by band is `<column> bands`. A position is named
/// as `explain` names it: a one-column unbanded index by its name, any other position as
/// `<index>[<p>] <column>`, with ` bands(<n>)` (its band count) when banded; `Positions`
/// lists the selections' and counted columns' positions in that order.
///
/// # Errors
///
/// As [`facets`]' planning.
pub fn explain_facets(reader: &impl Reader, q: &FacetQuery) -> Result<String> {
    let plan = plan_facets(reader, q)?;
    let def = &plan.def;
    let name = |c: &ColumnId| def.columns[c.index()].name.clone();
    let values = |vs: &[Value]| vs.iter().map(literal).collect::<Vec<_>>().join(", ");
    let counts: Vec<String> = plan
        .counts
        .iter()
        .map(|c| match plan.bands(*c) {
            Some(_) => format!("{} bands", name(c)),
            None => name(c),
        })
        .collect();
    let mut out = format!(
        "Facets {:?} {} counts=[{}]",
        plan.path,
        def.name,
        counts.join(", ")
    );
    if let Some(e) = plan.estimate {
        let _ = write!(out, " est={}", e.candidates);
    }
    if plan.forced {
        out.push_str(" (forced)");
    }
    out.push('\n');
    if plan.path != FacetPath::Scan && !plan.conds.is_empty() {
        let conds: Vec<String> = plan
            .conds
            .iter()
            .map(|c| {
                format!(
                    "{} in ({})",
                    position_name(def, &c.index, c.position),
                    values(&c.values)
                )
            })
            .collect();
        let _ = writeln!(out, "  Conditions {}", conds.join(" ∧ "));
    }
    if !plan.selections.is_empty() {
        let selections: Vec<String> = plan
            .selections
            .iter()
            .map(|(c, vs)| {
                let banded = if plan.bands(*c).is_some() {
                    " bands"
                } else {
                    ""
                };
                format!("{}{banded} in ({})", name(c), values(vs))
            })
            .collect();
        let _ = writeln!(out, "  Selections {}", selections.join(" ∧ "));
    }
    if let Some(r) = plan
        .request
        .as_ref()
        .filter(|_| plan.path != FacetPath::Scan)
    {
        let indexes = reader.indexes_of(plan.table);
        let positions: Vec<(IndexDef, u8)> = r
            .selections
            .iter()
            .map(FacetSelect::at)
            .chain(r.counts.iter().copied())
            .filter_map(|at| {
                let index = indexes.iter().find(|i| i.id == at.index)?;
                Some((index.clone(), at.position))
            })
            .collect();
        if positions.iter().any(|(i, _)| !i.is_plain_bitmap()) {
            let names: Vec<String> = positions
                .iter()
                .map(|(i, p)| position_name(def, i, *p))
                .collect();
            let _ = writeln!(out, "  Positions {}", names.join(", "));
        }
    }
    // Review of items 7–8 (L4): on the `Scan` path, the positions whose bounds the band
    // selections and counts use.
    if plan.path == FacetPath::Scan && !plan.banded.is_empty() {
        let names: Vec<String> = plan
            .banded
            .values()
            .map(|(i, p, _)| position_name(def, i, *p))
            .collect();
        let _ = writeln!(out, "  Bands {}", names.join(", "));
    }
    let filter = match plan.path {
        FacetPath::Bitmap => None,
        FacetPath::Fetch => plan.residual.as_ref(),
        FacetPath::Scan => plan.filter.as_ref(),
    };
    if let Some(f) = filter {
        let _ = writeln!(out, "  Filter {}", expr_text(def, f));
    }
    Ok(out)
}
