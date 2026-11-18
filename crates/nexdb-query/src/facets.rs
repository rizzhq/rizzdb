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

use std::collections::BTreeMap;
use std::fmt::Write as _;

use nexdb_core::query::{BoundExpr, Expr, Query};
use nexdb_core::{
    Batch, ColumnId, Error, IndexDef, Result, TableDef, TableId, TableStorage, Value,
};
use nexdb_txn::{Estimate, FacetCounts, FacetRequest, FacetSelect};

use crate::kernels::{Layout, select};
use crate::plan::{
    BITMAP_MAX_FRACTION_COLUMN, BITMAP_MAX_FRACTION_ROW, bitmap_index_on, equality_condition,
    expr_text, literal,
};
use crate::reader::Reader;

/// A facet query on one table (spec "Query layer").
#[derive(Clone, Debug, PartialEq)]
pub struct FacetQuery {
    /// The table.
    pub table: String,
    /// Any boolean expression; its bitmap-answerable conjuncts become the request's filters,
    /// the rest is the residual (`Fetch` and `Scan` paths). Applied to every count.
    pub filter: Option<Expr>,
    /// `(column, values)`: OR within, AND across, disjunctive; at most one per column.
    pub selections: Vec<(String, Vec<Value>)>,
    /// The columns whose values are counted.
    pub counts: Vec<String>,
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
        self.selections.push((column.to_owned(), values));
        self
    }

    /// Adds a counted column.
    #[must_use]
    pub fn count(mut self, column: &str) -> Self {
        self.counts.push(column.to_owned());
        self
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
    /// The filter's bitmap-answerable conjuncts (index, values).
    conds: Vec<(IndexDef, Vec<Value>)>,
    /// The other conjuncts.
    residual: Option<BoundExpr>,
    /// Per selection: its column and values.
    selections: Vec<(ColumnId, Vec<Value>)>,
    /// The counted columns.
    counts: Vec<ColumnId>,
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

/// The fraction for the path `Scan` uses on a table of this storage (spec "Facet paths"):
/// the table-columns scan on a column-primary table, the row scan otherwise.
fn scan_fraction(def: &TableDef) -> f64 {
    if def.storage == TableStorage::Column {
        BITMAP_MAX_FRACTION_COLUMN
    } else {
        BITMAP_MAX_FRACTION_ROW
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
    // The filter's conjuncts: exactly answered by a bitmap index (an equality or an `OR` of
    // equalities on a column whose `Value` equality is SQL equality), or residual.
    let mut conds = Vec::new();
    let mut rest = Vec::new();
    for e in filter
        .as_ref()
        .map(BoundExpr::conjuncts)
        .unwrap_or_default()
    {
        let exact = equality_condition(&def, e).and_then(|(c, values)| {
            let index = bitmap_index_on(&def, &indexes, c)?;
            def.columns[c.index()]
                .data_type
                .is_key_type()
                .then(|| (index.clone(), values))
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
    for (name, values) in &q.selections {
        let c = column(name)?;
        let data_type = def.columns[c.index()].data_type;
        if let Some(v) = values.iter().find(|v| !data_type.admits(v)) {
            return Err(invalid(format!("{v:?} is not a value of column {name:?}")));
        }
        if selections.iter().any(|(x, _)| *x == c) {
            return Err(invalid(format!("two selections on column {name:?}")));
        }
        selections.push((c, values.clone()));
    }
    let counts = q
        .counts
        .iter()
        .map(|name| column(name))
        .collect::<Result<Vec<_>>>()?;
    let index_of = |c: ColumnId| bitmap_index_on(&def, &indexes, c).map(|i| i.id);
    let request = (|| {
        Some(FacetRequest {
            table,
            filters: conds
                .iter()
                .map(|(i, values)| FacetSelect {
                    index: i.id,
                    values: values.clone(),
                })
                .collect(),
            selections: selections
                .iter()
                .map(|(c, values)| {
                    Some(FacetSelect {
                        index: index_of(*c)?,
                        values: values.clone(),
                    })
                })
                .collect::<Option<_>>()?,
            counts: counts.iter().map(|c| index_of(*c)).collect::<Option<_>>()?,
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
            #[allow(clippy::cast_precision_loss)]
            let within = estimate
                .is_some_and(|e| e.candidates as f64 <= scan_fraction(&def) * e.rows as f64);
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
        for r in rows {
            for (m, (_, values, column)) in meets.iter_mut().zip(&selected) {
                *m = values.contains(&column.get(r));
            }
            if meets.iter().all(|m| *m) {
                self.matched += 1;
            }
            for (counts, (c, column)) in self.columns.iter_mut().zip(&counted) {
                let meets_others = selected.iter().zip(&meets).all(|((s, ..), m)| *m || s == c);
                if meets_others {
                    *counts.entry(column.get(r)).or_default() += 1;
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
/// value its column's type does not admit, two selections on one column, a forced `Bitmap` or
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
///   Conditions <index> in (<values>) ∧ …     (Bitmap and Fetch)
///   Selections <column> in (<values>) ∧ …
///   Filter <expression>                       (Fetch: the residual; Scan: the filter)
/// ```
///
/// # Errors
///
/// As [`facets`]' planning.
pub fn explain_facets(reader: &impl Reader, q: &FacetQuery) -> Result<String> {
    let plan = plan_facets(reader, q)?;
    let def = &plan.def;
    let name = |c: &ColumnId| def.columns[c.index()].name.clone();
    let values = |vs: &[Value]| vs.iter().map(literal).collect::<Vec<_>>().join(", ");
    let counts: Vec<String> = plan.counts.iter().map(name).collect();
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
            .map(|(i, vs)| format!("{} in ({})", i.name, values(vs)))
            .collect();
        let _ = writeln!(out, "  Conditions {}", conds.join(" ∧ "));
    }
    if !plan.selections.is_empty() {
        let selections: Vec<String> = plan
            .selections
            .iter()
            .map(|(c, vs)| format!("{} in ({})", name(c), values(vs)))
            .collect();
        let _ = writeln!(out, "  Selections {}", selections.join(" ∧ "));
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
