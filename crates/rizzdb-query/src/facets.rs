//! Phase 24 (ADR 0032, spec "Facet paths", item 9): facet queries. A [`FacetQuery`] counts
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
//! Phase 24b (ADR 0033): a column resolves to the lowest `(index, position)` that holds it
//! unbanded; a column addressed **by band** ([`FacetQuery::select_bands`],
//! [`FacetQuery::count_bands`]) to the lowest one that bands it, whose `Bands` the `Fetch`
//! and `Scan` paths apply (`Bands::band_value`), so the three paths count the same bands. A
//! banded position never answers a filter conjunct on the raw column.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::{BoundExpr, Expr, Query};
use rizzdb_core::{
    Bands, Batch, ColumnId, Error, IndexDef, Result, TableDef, TableId, TableStorage, Value,
};
use rizzdb_txn::{Estimate, FacetCounts, FacetRequest, FacetSelect, IndexColumn};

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
    /// A forced path (no fallback); `None` chooses by rule.
    pub force: Option<FacetPath>,
}

impl FacetQuery {
    /// A facet query on `table` with no filter, selection or count.
    pub fn table(table: &str) -> Self {
        Self {
            table: table.to_owned(),
            filter: None,
            selections: Vec::new(),
            counts: Vec::new(),
            force: None,
        }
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
}

fn plan_facets(reader: &impl Reader, q: &FacetQuery) -> Result<FacetPlan> {
    let table = reader.table_id(&q.table)?;
    let def = reader.table_def(table)?;
    let indexes = reader.indexes_of(table);
    let mut query = Query::table(&q.table);
    query.filter.clone_from(&q.filter);
    let filter = query.bind(&def)?.filter;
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
    // A column's position: the banded one it resolved to, else the lowest unbanded one.
    let position_of = |c: ColumnId| match banded.get(&c) {
        Some((index, p, _)) => Some(IndexColumn::new(index.id, *p)),
        None => bitmap_index_on(&def, &indexes, c).map(|(i, p)| IndexColumn::new(i.id, p)),
    };
    let request = (|| {
        Some(FacetRequest {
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
    })()
    // A request naming no index is not one (`Scan`, or the engine's error when forced).
    .filter(|r| {
        q.force.is_some()
            || !(r.filters.is_empty() && r.counts.is_empty() && r.selections.is_empty())
    });
    let mut needed: Vec<ColumnId> = selections.iter().map(|(c, _)| *c).collect();
    needed.extend(&counts);
    if let Some(f) = &filter {
        f.columns(&mut needed);
    }
    needed.sort_unstable();
    needed.dedup();
    let mut estimate = None;
    let path = match (q.force, &request) {
        (Some(FacetPath::Bitmap), None) | (Some(FacetPath::Fetch), None) => {
            return Err(invalid(format!(
                "a selection or counted column of {:?} has no bitmap index",
                def.name
            )));
        }
        (Some(FacetPath::Bitmap), Some(_)) if residual.is_some() => {
            return Err(invalid(format!(
                "the bitmap facet path cannot answer the filter conjunct {}",
                expr_text(&def, residual.as_ref().expect("a residual"))
            )));
        }
        (Some(path), _) => path,
        (None, None) => FacetPath::Scan,
        (None, Some(_)) if residual.is_none() => FacetPath::Bitmap,
        (None, Some(r)) => {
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
        banded,
        request,
        needed,
        path,
        forced: q.force.is_some(),
        estimate,
    })
}

/// The counts of the `Fetch` and `Scan` paths, folded batch by batch.
struct Counter<'p> {
    plan: &'p FacetPlan,
    matched: usize,
    columns: Vec<BTreeMap<Value, usize>>,
    rows: usize,
}

impl<'p> Counter<'p> {
    fn new(plan: &'p FacetPlan) -> Self {
        Self {
            plan,
            matched: 0,
            columns: vec![BTreeMap::new(); plan.counts.len()],
            rows: 0,
        }
    }

    /// Folds a batch of `plan.needed`: the rows where the whole filter is `TRUE`, each counted
    /// in every column whose filters and other selections it meets (disjunctive).
    fn fold(&mut self, batch: &Batch) {
        let plan = self.plan;
        self.rows += batch.len();
        let layout = Layout(&plan.needed);
        let rows = select(plan.filter.as_ref(), batch, &layout);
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
        let mut meets = vec![false; selected.len()];
        // Phase 24b: a column addressed by band is compared and counted by its band.
        for r in rows {
            for (m, (c, values, column)) in meets.iter_mut().zip(&selected) {
                *m = values.contains(&plan.code(*c, column.get(r)));
            }
            if meets.iter().all(|m| *m) {
                self.matched += 1;
            }
            for (counts, (c, column)) in self.columns.iter_mut().zip(&counted) {
                let meets_others = selected.iter().zip(&meets).all(|((s, ..), m)| *m || s == c);
                if meets_others {
                    *counts.entry(plan.code(*c, column.get(r))).or_default() += 1;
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
    let stream = if plan.def.storage == TableStorage::Column {
        reader.table_columns(plan.table, &plan.needed, None)?
    } else {
        reader.rows(plan.table, &plan.needed)?
    };
    for batch in stream {
        counter.fold(&batch?);
    }
    Ok(counter.finish())
}

fn fetch_counts(plan: &FacetPlan, batch: &Batch) -> FacetCounts {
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
    let plan = plan_facets(reader, q)?;
    let request = plan.request.as_ref();
    let not_covered = |e: &Error| matches!(e, Error::NotCovered { .. });
    match plan.path {
        FacetPath::Bitmap => {
            let r = request.expect("a request");
            let counts = if plan.forced {
                reader.facet_counts_filtered(r)
            } else {
                reader.try_facet_counts_filtered(r)
            };
            match counts {
                Err(e) if !plan.forced && not_covered(&e) => {
                    Ok((scan_counts(reader, &plan)?, FacetPath::Scan))
                }
                counts => Ok((counts?, FacetPath::Bitmap)),
            }
        }
        FacetPath::Fetch => {
            let r = request.expect("a request");
            let batch = if plan.forced {
                reader.facet_candidates(r, &plan.needed)
            } else {
                reader.try_facet_candidates(r, &plan.needed)
            };
            match batch {
                Err(e) if !plan.forced && not_covered(&e) => {
                    Ok((scan_counts(reader, &plan)?, FacetPath::Scan))
                }
                batch => Ok((fetch_counts(&plan, &batch?), FacetPath::Fetch)),
            }
        }
        FacetPath::Scan => Ok((scan_counts(reader, &plan)?, FacetPath::Scan)),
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
