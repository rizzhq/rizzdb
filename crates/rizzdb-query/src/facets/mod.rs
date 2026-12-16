//! Facet queries (ADR-0032). A [`FacetQuery`] counts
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
//! Under ADR-0033, a column resolves to the lowest `(index, position)` that holds it
//! unbanded; a column addressed **by band** ([`FacetQuery::select_bands`],
//! [`FacetQuery::count_bands`]) to the lowest one that bands it, whose `Bands` the `Fetch`
//! and `Scan` paths apply (`Bands::band_value`), so the three paths count the same bands. A
//! banded position never answers a filter conjunct on the raw column.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Bound;

use crate::{BoundExpr, Expr};
use rizzdb_core::{
    Bands, ColumnId, DataType, IndexDef, IndexId, Result, TableDef, TableId, Value, ValueRange,
};
use rizzdb_txn::{Candidates, Estimate, FacetRequest, FacetSelect};

use crate::facets::support::{expr_text, literal, position_name};
use crate::reader::Reader;

/// How a selection or a count addresses its column: by value, or by band (band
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
    /// `(fulltext index, query)`: only the rows the full-text query matches are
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

    /// Counts only the rows that the full-text `query` matches in the `FULLTEXT`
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

    /// Adds a selection of bands of a banded column (OR within, AND across,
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

    /// Counts `column` by band (`(Value::Int64(band), rows)`, band order), under the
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
    def: std::sync::Arc<TableDef>,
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
    /// The columns addressed by band, each with the lowest `(index, position)`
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
    /// The full-text match (row sequences) when the query has one, intersected with
    /// the rows of ordered ranges.
    rows: Option<Candidates>,
    /// The rows outside ordered ranges, left out.
    rows_not: Option<Candidates>,
}

mod bitmap_exec;
mod plan;
mod sort_rows;
pub(crate) mod support;

pub use bitmap_exec::facets;
pub use sort_rows::{FacetRows, facet_rows, facet_rows_after};
pub use support::BitmapCond;

use plan::plan_facets;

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
/// A counted column addressed by band is `<column> bands`. A position is named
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
