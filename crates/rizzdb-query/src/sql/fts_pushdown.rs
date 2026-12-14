//! SQL Full-Text Search predicate (`fts_match`, `MATCH ... AGAINST`) and `bm25()` ranking
//! pushdown (`ADR-0052`).
//!
//! Pushes single-table `SELECT` queries referencing `FTS_MATCH`, `FTS_MATCH_COLS`, or `BM25`
//! directly onto [`Reader::fts_search`] / [`Reader::fts_rank_scored`] and projected
//! [`Reader::fetch_rows_columns`], avoiding full table scans whenever `WHERE` contains an FTS
//! conjunct and using Block-Max WAND top-K directly for `ORDER BY bm25(...) DESC LIMIT k`.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use rizzdb_core::{
    ColumnId, DataType, Error, IndexDef, KeyRange, Result, RowId, TableDef, TableId, Value,
};
use rizzdb_txn::Candidates;

use crate::reader::Reader;
use crate::{AggFunc, Order, ResultSet};

use super::expr_eval::{
    AggSpec, ExprAggState, SqlSetValue, apply_post_ops_with_keys, build_agg_base_cols,
    build_scan_schema, cmp_order_val, collect_aggs, eval_row_order_keys, eval_sql_expr_with,
    expand_group_by_aliases, expr_contains_agg, finish_agg_rows, infer_empty_meta,
    reconcile_sort_keys, resolve_col_in_meta, rows_to_result_set, select_item_name,
};
use super::parser::{ColRef, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

/// Resolved `(fulltext_index_name, query_text)` pair for an FTS match or BM25 call.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FtsSpec {
    index_name: String,
    query: String,
}

fn is_fts_func_name(name: &str) -> bool {
    matches!(name, "FTS_MATCH" | "FTS_MATCH_COLS" | "BM25")
}

fn expr_has_fts(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Func { name, args } => is_fts_func_name(name) || args.iter().any(expr_has_fts),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_has_fts(a) || expr_has_fts(b),
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) | SqlExpr::Cast { expr: a, .. } => {
            expr_has_fts(a)
        }
        SqlExpr::Like { expr, pattern, .. } => expr_has_fts(expr) || expr_has_fts(pattern),
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_some_and(expr_has_fts),
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_fts)
                || branches
                    .iter()
                    .any(|(w, t)| expr_has_fts(w) || expr_has_fts(t))
                || else_expr.as_deref().is_some_and(expr_has_fts)
        }
        SqlExpr::InSet { expr, .. } => expr_has_fts(expr),
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
    }
}

/// Returns `true` if any clause of `select` references `FTS_MATCH`, `MATCH ... AGAINST`, or `BM25`.
pub(super) fn select_has_fts_expr(select: &SelectStmt) -> bool {
    select.filter.as_ref().is_some_and(expr_has_fts)
        || select.having.as_ref().is_some_and(expr_has_fts)
        || select.group_by.iter().any(expr_has_fts)
        || select.items.iter().any(|it| match it {
            SelectItem::Expr { expr, .. } => expr_has_fts(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_has_fts(e),
            _ => false,
        })
}

fn split_conjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    if let SqlExpr::And(a, b) = expr {
        split_conjuncts(a, out);
        split_conjuncts(b, out);
    } else {
        out.push(expr);
    }
}

fn literal_text(expr: &SqlExpr, context: &str) -> Result<Option<String>> {
    match expr {
        SqlExpr::Literal(Value::Text(s)) => Ok(Some(s.to_string())),
        SqlExpr::Literal(Value::Null) => Ok(None),
        _ => Err(invalid(format!(
            "{context} expects a TEXT literal or parameter"
        ))),
    }
}

fn resolve_single_fts_index<'a>(def: &TableDef, indexes: &'a [IndexDef]) -> Result<&'a IndexDef> {
    let fts: Vec<&IndexDef> = indexes.iter().filter(|i| i.is_fulltext()).collect();
    match fts.as_slice() {
        [only] => Ok(*only),
        [] => Err(invalid(format!(
            "table {:?} has no FULLTEXT index",
            def.name
        ))),
        _ => Err(invalid(format!(
            "table {:?} has multiple FULLTEXT indexes; specify the index name explicitly",
            def.name
        ))),
    }
}

fn resolve_named_fts_index<'a>(
    def: &TableDef,
    indexes: &'a [IndexDef],
    name: &str,
) -> Result<&'a IndexDef> {
    let idx = indexes.iter().find(|i| i.name == name).ok_or_else(|| {
        invalid(format!(
            "unknown FULLTEXT index {name:?} on table {:?}",
            def.name
        ))
    })?;
    if !idx.is_fulltext() {
        return Err(invalid(format!(
            "index {:?} on table {:?} is not a FULLTEXT index",
            idx.name, def.name
        )));
    }
    Ok(idx)
}

fn resolve_cols_fts_index<'a>(
    def: &TableDef,
    indexes: &'a [IndexDef],
    cols: &[ColumnId],
) -> Result<&'a IndexDef> {
    if let Some(exact) = indexes
        .iter()
        .find(|i| i.is_fulltext() && i.columns() == cols)
    {
        return Ok(exact);
    }
    let mut want_sorted = cols.to_vec();
    want_sorted.sort_unstable();
    want_sorted.dedup();
    if let Some(by_set) = indexes.iter().find(|i| {
        if !i.is_fulltext() {
            return false;
        }
        let mut have = i.columns().to_vec();
        have.sort_unstable();
        have.dedup();
        have == want_sorted
    }) {
        return Ok(by_set);
    }
    Err(invalid(format!(
        "no FULLTEXT index on table {:?} matches the specified columns",
        def.name
    )))
}

/// Parses an `FTS_MATCH` or `FTS_MATCH_COLS` call into `Some(Some(spec))` (valid non-null query),
/// `Some(None)` (NULL query -> always false), or `None` (not an FTS match function).
fn parse_fts_match_call(
    expr: &SqlExpr,
    def: &TableDef,
    indexes: &[IndexDef],
) -> Result<Option<Option<FtsSpec>>> {
    let SqlExpr::Func { name, args } = expr else {
        return Ok(None);
    };
    match name.as_str() {
        "FTS_MATCH" => match args.as_slice() {
            [q_expr] => {
                let idx = resolve_single_fts_index(def, indexes)?;
                let Some(query) = literal_text(q_expr, "fts_match(query)")? else {
                    return Ok(Some(None));
                };
                Ok(Some(Some(FtsSpec {
                    index_name: idx.name.clone(),
                    query,
                })))
            }
            [idx_expr, q_expr] => {
                let Some(idx_name) = literal_text(idx_expr, "fts_match(index_name, query)")? else {
                    return Err(invalid("fts_match index name must not be NULL"));
                };
                let idx = resolve_named_fts_index(def, indexes, &idx_name)?;
                let Some(query) = literal_text(q_expr, "fts_match(index_name, query)")? else {
                    return Ok(Some(None));
                };
                Ok(Some(Some(FtsSpec {
                    index_name: idx.name.clone(),
                    query,
                })))
            }
            _ => Err(invalid(
                "fts_match expects 1 or 2 arguments: fts_match([index_name, ]query)",
            )),
        },
        "FTS_MATCH_COLS" => {
            if args.len() < 2 {
                return Err(invalid(
                    "MATCH (...) AGAINST (...) requires at least one column",
                ));
            }
            let mut cols = Vec::with_capacity(args.len() - 1);
            for a in &args[..args.len() - 1] {
                let SqlExpr::Column(c) = a else {
                    return Err(invalid("MATCH (...) expects column names"));
                };
                let cid =
                    def.live_column_named(&c.column)
                        .ok_or_else(|| Error::UnknownColumnName {
                            name: c.column.clone(),
                        })?;
                cols.push(cid);
            }
            let idx = resolve_cols_fts_index(def, indexes, &cols)?;
            let Some(query) = literal_text(args.last().expect("len >= 2"), "AGAINST(query)")?
            else {
                return Ok(Some(None));
            };
            Ok(Some(Some(FtsSpec {
                index_name: idx.name.clone(),
                query,
            })))
        }
        _ => Ok(None),
    }
}

/// Context for resolving a 0-argument `bm25()` call from a single `WHERE` FTS predicate.
#[derive(Clone, Copy)]
enum DefaultBm25<'a> {
    None,
    NullQuery,
    Spec(&'a FtsSpec),
}

/// Parses a `BM25` call into `Some(Some(spec))`, `Some(None)` (NULL query -> 0.0), or `None`.
fn parse_bm25_call(
    expr: &SqlExpr,
    def: &TableDef,
    indexes: &[IndexDef],
    default_spec: DefaultBm25<'_>,
) -> Result<Option<Option<FtsSpec>>> {
    let SqlExpr::Func { name, args } = expr else {
        return Ok(None);
    };
    if name != "BM25" {
        return Ok(None);
    }
    match args.as_slice() {
        [] => match default_spec {
            DefaultBm25::Spec(s) => Ok(Some(Some(s.clone()))),
            DefaultBm25::NullQuery => Ok(Some(None)),
            DefaultBm25::None => Err(invalid(
                "bm25() with no arguments requires a single fts_match / MATCH ... AGAINST predicate in WHERE",
            )),
        },
        [q_expr] => {
            let idx = resolve_single_fts_index(def, indexes)?;
            let Some(query) = literal_text(q_expr, "bm25(query)")? else {
                return Ok(Some(None));
            };
            Ok(Some(Some(FtsSpec {
                index_name: idx.name.clone(),
                query,
            })))
        }
        [idx_expr, q_expr] => {
            let Some(idx_name) = literal_text(idx_expr, "bm25(index_name, query)")? else {
                return Err(invalid("bm25 index name must not be NULL"));
            };
            let idx = resolve_named_fts_index(def, indexes, &idx_name)?;
            let Some(query) = literal_text(q_expr, "bm25(index_name, query)")? else {
                return Ok(Some(None));
            };
            Ok(Some(Some(FtsSpec {
                index_name: idx.name.clone(),
                query,
            })))
        }
        _ => Err(invalid(
            "bm25 expects 0, 1, or 2 arguments: bm25([[index_name, ]query])",
        )),
    }
}

/// Collects all distinct `FTS_MATCH*` and `BM25` specs anywhere inside `expr`.
fn collect_expr_fts_specs(
    expr: &SqlExpr,
    def: &TableDef,
    indexes: &[IndexDef],
    default_spec: DefaultBm25<'_>,
    match_specs: &mut Vec<FtsSpec>,
    bm25_specs: &mut Vec<FtsSpec>,
) -> Result<()> {
    if let Some(opt) = parse_fts_match_call(expr, def, indexes)? {
        if let Some(spec) = opt
            && !match_specs.contains(&spec)
        {
            match_specs.push(spec);
        }
        return Ok(());
    }
    if let Some(opt) = parse_bm25_call(expr, def, indexes, default_spec)? {
        if let Some(spec) = opt
            && !bm25_specs.contains(&spec)
        {
            bm25_specs.push(spec);
        }
        return Ok(());
    }
    match expr {
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_expr_fts_specs(a, def, indexes, default_spec, match_specs, bm25_specs)?;
            }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_expr_fts_specs(a, def, indexes, default_spec, match_specs, bm25_specs)?;
            collect_expr_fts_specs(b, def, indexes, default_spec, match_specs, bm25_specs)?;
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) | SqlExpr::Cast { expr: a, .. } => {
            collect_expr_fts_specs(a, def, indexes, default_spec, match_specs, bm25_specs)?;
        }
        SqlExpr::Like { expr, pattern, .. } => {
            collect_expr_fts_specs(expr, def, indexes, default_spec, match_specs, bm25_specs)?;
            collect_expr_fts_specs(pattern, def, indexes, default_spec, match_specs, bm25_specs)?;
        }
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_expr_fts_specs(a, def, indexes, default_spec, match_specs, bm25_specs)?;
            }
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(o) = operand {
                collect_expr_fts_specs(o, def, indexes, default_spec, match_specs, bm25_specs)?;
            }
            for (w, t) in branches {
                collect_expr_fts_specs(w, def, indexes, default_spec, match_specs, bm25_specs)?;
                collect_expr_fts_specs(t, def, indexes, default_spec, match_specs, bm25_specs)?;
            }
            if let Some(el) = else_expr {
                collect_expr_fts_specs(el, def, indexes, default_spec, match_specs, bm25_specs)?;
            }
        }
        SqlExpr::InSet { expr, .. } => {
            collect_expr_fts_specs(expr, def, indexes, default_spec, match_specs, bm25_specs)?;
        }
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
    }
    Ok(())
}

/// Collects non-FTS column references inside `expr` (skips columns inside `FTS_MATCH_COLS`).
fn collect_non_fts_cols(expr: &SqlExpr, out: &mut Vec<ColRef>) {
    if let SqlExpr::Func { name, .. } = expr
        && is_fts_func_name(name)
    {
        return;
    }
    match expr {
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_non_fts_cols(a, out);
            }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_non_fts_cols(a, out);
            collect_non_fts_cols(b, out);
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => collect_non_fts_cols(a, out),
        SqlExpr::Like { expr, pattern, .. } => {
            collect_non_fts_cols(expr, out);
            collect_non_fts_cols(pattern, out);
        }
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_non_fts_cols(a, out);
            }
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(o) = operand {
                collect_non_fts_cols(o, out);
            }
            for (w, t) in branches {
                collect_non_fts_cols(w, out);
                collect_non_fts_cols(t, out);
            }
            if let Some(el) = else_expr {
                collect_non_fts_cols(el, out);
            }
        }
        SqlExpr::Column(c) => out.push(c.clone()),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
    }
}

/// Resolved non-FTS trailing tie-breaker expression for `ORDER BY bm25(...) DESC, ... LIMIT k`.
#[derive(Clone)]
enum TieKeyExpr {
    /// Direct live column of the base table (enables zero-alloc column extraction and PK /
    /// ordered-index tie-group walks).
    Col(ColumnId),
    /// General non-FTS SQL expression evaluated over `tie_cols`.
    Expr(SqlExpr),
}

/// Planned Block-Max WAND Top-K pushdown for `WHERE fts_match(...) ORDER BY bm25(...) DESC [, ...]
/// LIMIT limit [OFFSET offset]`.
struct TopKBm25Plan {
    spec: FtsSpec,
    limit: usize,
    offset: usize,
    tie_keys: Vec<(TieKeyExpr, Order)>,
    tie_cols: Vec<ColumnId>,
    tie_meta: Vec<(String, DataType)>,
    tie_quals: Vec<String>,
}

/// Planned single-table SQL FTS query.
pub(crate) struct FtsSelectPlan {
    table_id: TableId,
    pub(crate) def: TableDef,
    indexes: Vec<IndexDef>,
    where_fts: Vec<FtsSpec>,
    /// True when a `WHERE` FTS conjunct had a `NULL` query (always matches 0 rows).
    null_where_fts: bool,
    default_spec: Option<FtsSpec>,
    post_filter: Option<SqlExpr>,
    all_match_specs: Vec<FtsSpec>,
    all_bm25_specs: Vec<FtsSpec>,
    pub(crate) needed_cols: Vec<ColumnId>,
    pub(crate) needed_meta: Vec<(String, DataType)>,
    pub(crate) needed_quals: Vec<String>,
    is_agg: bool,
    /// When `Some`, `ORDER BY bm25(...) DESC [, tie_breakers...] LIMIT limit [OFFSET offset]`
    /// is answered by Block-Max WAND (`fts_rank_scored` / `fts_rank_scored_with_ties`).
    top_k_bm25: Option<TopKBm25Plan>,
}

impl FtsSelectPlan {
    fn plan_line(&self) -> String {
        if let Some(ref tk) = self.top_k_bm25 {
            if tk.tie_keys.is_empty() {
                return format!(
                    "FtsIndexScan {} query={:?} top_k={} offset={}",
                    tk.spec.index_name, tk.spec.query, tk.limit, tk.offset
                );
            }
            return format!(
                "FtsIndexScan {} query={:?} top_k={} offset={} ties={}",
                tk.spec.index_name,
                tk.spec.query,
                tk.limit,
                tk.offset,
                tk.tie_keys.len()
            );
        }
        if !self.where_fts.is_empty() {
            let parts: Vec<String> = self
                .where_fts
                .iter()
                .map(|s| format!("{}({:?})", s.index_name, s.query))
                .collect();
            return format!("FtsIndexScan {}", parts.join(" AND "));
        }
        format!("TableScan {} (with FTS expressions)", self.def.name)
    }
}

fn resolve_table_col(col: &ColRef, def: &TableDef, qualifier: &str) -> Option<ColumnId> {
    if let Some(t) = &col.table
        && t != qualifier
    {
        return None;
    }
    def.live_column_named(&col.column)
}

struct ResolvedTieKeys {
    tie_keys: Vec<(TieKeyExpr, Order)>,
    tie_cols: Vec<ColumnId>,
    tie_meta: Vec<(String, DataType)>,
    tie_quals: Vec<String>,
}

/// Resolves trailing `ORDER BY` items (`select.order_by[1..]`) into concrete non-FTS tie-breaker
/// keys and the minimal set of table columns needed to evaluate them. Returns `None` if any
/// trailing item references an FTS function, an aggregate, `Json`, an invalid ordinal, or an
/// ambiguous alias (deferring cleanly to the general path).
fn resolve_tie_keys(
    order_tail: &[OrderItem],
    select: &SelectStmt,
    def: &TableDef,
    qualifier: &str,
) -> Option<ResolvedTieKeys> {
    if order_tail.is_empty() {
        return Some(ResolvedTieKeys {
            tie_keys: Vec::new(),
            tie_cols: Vec::new(),
            tie_meta: Vec::new(),
            tie_quals: Vec::new(),
        });
    }

    enum SelectTarget {
        Col(ColumnId),
        Expr(SqlExpr),
        Fts,
    }

    let mut expanded: Vec<(String, SelectTarget)> = Vec::new();
    for (i, item) in select.items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => {
                for (cid, col) in def.live_columns() {
                    expanded.push((col.name.clone(), SelectTarget::Col(cid)));
                }
            }
            SelectItem::QualifiedWildcard(q) if q == qualifier => {
                for (cid, col) in def.live_columns() {
                    expanded.push((col.name.clone(), SelectTarget::Col(cid)));
                }
            }
            SelectItem::QualifiedWildcard(_) => return None,
            SelectItem::Column { col, alias } => {
                let cid = resolve_table_col(col, def, qualifier)?;
                let name = alias.clone().unwrap_or_else(|| col.column.clone());
                expanded.push((name, SelectTarget::Col(cid)));
            }
            SelectItem::Expr { expr, .. } => {
                let name = select_item_name(item, i);
                if expr_has_fts(expr) {
                    expanded.push((name, SelectTarget::Fts));
                } else if let SqlExpr::Column(c) = expr {
                    let cid = resolve_table_col(c, def, qualifier)?;
                    expanded.push((name, SelectTarget::Col(cid)));
                } else {
                    expanded.push((name, SelectTarget::Expr(expr.clone())));
                }
            }
            SelectItem::Agg { .. } => return None,
        }
        if rizzdb_sql::Limit::Columns.max() < expanded.len() {
            return None;
        }
    }

    let mut tie_keys = Vec::with_capacity(order_tail.len());
    let mut tie_col_set: BTreeSet<ColumnId> = BTreeSet::new();
    for item in order_tail {
        let key_expr = match &item.target {
            OrderTarget::Col(col) => {
                if col.table.is_some() {
                    let cid = resolve_table_col(col, def, qualifier)?;
                    TieKeyExpr::Col(cid)
                } else {
                    let matches: Vec<usize> = expanded
                        .iter()
                        .enumerate()
                        .filter(|(_, (n, _))| *n == col.column)
                        .map(|(i, _)| i)
                        .collect();
                    match matches.as_slice() {
                        [one] => match &expanded[*one].1 {
                            SelectTarget::Col(cid) => TieKeyExpr::Col(*cid),
                            SelectTarget::Expr(e) => TieKeyExpr::Expr(e.clone()),
                            SelectTarget::Fts => return None,
                        },
                        [] => TieKeyExpr::Col(resolve_table_col(col, def, qualifier)?),
                        _ => return None,
                    }
                }
            }
            OrderTarget::Ordinal(n) => {
                let idx = n.checked_sub(1)?;
                match &expanded.get(idx)?.1 {
                    SelectTarget::Col(cid) => TieKeyExpr::Col(*cid),
                    SelectTarget::Expr(e) => TieKeyExpr::Expr(e.clone()),
                    SelectTarget::Fts => return None,
                }
            }
            OrderTarget::Expr(e) => {
                if expr_has_fts(e) {
                    return None;
                }
                if let SqlExpr::Column(c) = e {
                    TieKeyExpr::Col(resolve_table_col(c, def, qualifier)?)
                } else {
                    TieKeyExpr::Expr(e.clone())
                }
            }
            OrderTarget::Agg { .. } => return None,
        };
        match &key_expr {
            TieKeyExpr::Col(cid) => {
                if def.columns[cid.index()].data_type == DataType::Json {
                    return None;
                }
                tie_col_set.insert(*cid);
            }
            TieKeyExpr::Expr(e) => {
                let mut refs = Vec::new();
                collect_non_fts_cols(e, &mut refs);
                for c in refs {
                    let cid = resolve_table_col(&c, def, qualifier)?;
                    tie_col_set.insert(cid);
                }
            }
        }
        tie_keys.push((key_expr, item.order));
    }

    let tie_cols: Vec<ColumnId> = tie_col_set.into_iter().collect();
    let tie_meta: Vec<(String, DataType)> = tie_cols
        .iter()
        .map(|cid| {
            let col = &def.columns[cid.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();
    let tie_quals = vec![qualifier.to_owned(); tie_cols.len()];
    Some(ResolvedTieKeys {
        tie_keys,
        tie_cols,
        tie_meta,
        tie_quals,
    })
}

/// Checks if `order` orders descending by a `BM25` expression matching `spec` (either directly,
/// by SELECT alias, or by 1-based ordinal).
fn order_matches_bm25_desc(
    order: &OrderItem,
    select: &SelectStmt,
    def: &TableDef,
    indexes: &[IndexDef],
    spec: &FtsSpec,
) -> bool {
    if !order.order.is_desc() {
        return false;
    }
    let check_expr = |e: &SqlExpr| -> bool {
        matches!(
            parse_bm25_call(e, def, indexes, DefaultBm25::Spec(spec)),
            Ok(Some(Some(ref s))) if s == spec
        )
    };
    let live_cols: Vec<&str> = def.live_columns().map(|(_, c)| c.name.as_str()).collect();
    match &order.target {
        OrderTarget::Expr(e) => check_expr(e),
        OrderTarget::Col(c) if c.table.is_none() => {
            let mut match_count = 0usize;
            let mut matched_bm25 = false;
            for (i, item) in select.items.iter().enumerate() {
                match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                        for &col_name in &live_cols {
                            if col_name == c.column {
                                match_count += 1;
                                matched_bm25 = false;
                            }
                        }
                    }
                    SelectItem::Expr { expr, .. } => {
                        if select_item_name(item, i) == c.column {
                            match_count += 1;
                            matched_bm25 = check_expr(expr);
                        }
                    }
                    _ => {
                        if select_item_name(item, i) == c.column {
                            match_count += 1;
                            matched_bm25 = false;
                        }
                    }
                }
            }
            match_count == 1 && matched_bm25
        }
        OrderTarget::Ordinal(ord) => {
            let Some(target_idx) = ord.checked_sub(1) else {
                return false;
            };
            let mut expanded_idx = 0usize;
            for item in &select.items {
                match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                        expanded_idx += live_cols.len();
                        if target_idx < expanded_idx {
                            return false;
                        }
                    }
                    SelectItem::Expr { expr, .. } => {
                        if expanded_idx == target_idx {
                            return check_expr(expr);
                        }
                        expanded_idx += 1;
                    }
                    _ => {
                        if expanded_idx == target_idx {
                            return false;
                        }
                        expanded_idx += 1;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

pub(crate) fn plan_fts_select(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Option<FtsSelectPlan>> {
    if !select_has_fts_expr(select) {
        return Ok(None);
    }
    if !select.joins.is_empty() {
        return Err(invalid(
            "fts_match / MATCH ... AGAINST / bm25 are currently supported on single-table queries",
        ));
    }
    let Some(from) = &select.from else {
        return Err(invalid("fts_match / bm25 requires a FROM table"));
    };
    if from.subquery.is_some() {
        return Err(invalid(
            "fts_match / bm25 requires a base table in FROM, not a subquery",
        ));
    }
    let table_id = reader.table_id(&from.name)?;
    let def = reader.table_def(table_id)?;
    let indexes = reader.indexes_of(table_id);
    let qualifier = from.alias.clone().unwrap_or_else(|| from.name.clone());

    let mut where_fts: Vec<FtsSpec> = Vec::new();
    let mut null_where_fts = false;
    let mut rest_conjuncts: Vec<SqlExpr> = Vec::new();
    if let Some(f) = &select.filter {
        let mut conj = Vec::new();
        split_conjuncts(f, &mut conj);
        for c in conj {
            if let Some(opt) = parse_fts_match_call(c, &def, &indexes)? {
                match opt {
                    Some(spec) => {
                        if !where_fts.contains(&spec) {
                            where_fts.push(spec);
                        }
                    }
                    None => null_where_fts = true,
                }
            } else {
                rest_conjuncts.push(c.clone());
            }
        }
    }
    let post_filter = rest_conjuncts
        .into_iter()
        .reduce(|a, b| SqlExpr::And(Box::new(a), Box::new(b)));
    let default_spec = if where_fts.len() == 1 && !null_where_fts {
        Some(where_fts[0].clone())
    } else {
        None
    };
    let default_bm25 = match &default_spec {
        Some(spec) => DefaultBm25::Spec(spec),
        None if null_where_fts && where_fts.is_empty() => DefaultBm25::NullQuery,
        None => DefaultBm25::None,
    };

    let mut all_match_specs = where_fts.clone();
    let mut all_bm25_specs = Vec::new();
    if let Some(pf) = &post_filter {
        collect_expr_fts_specs(
            pf,
            &def,
            &indexes,
            default_bm25,
            &mut all_match_specs,
            &mut all_bm25_specs,
        )?;
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            collect_expr_fts_specs(
                expr,
                &def,
                &indexes,
                default_bm25,
                &mut all_match_specs,
                &mut all_bm25_specs,
            )?;
        }
    }
    for g in &select.group_by {
        collect_expr_fts_specs(
            g,
            &def,
            &indexes,
            default_bm25,
            &mut all_match_specs,
            &mut all_bm25_specs,
        )?;
    }
    if let Some(h) = &select.having {
        collect_expr_fts_specs(
            h,
            &def,
            &indexes,
            default_bm25,
            &mut all_match_specs,
            &mut all_bm25_specs,
        )?;
    }
    for o in &select.order_by {
        if let OrderTarget::Expr(e) = &o.target {
            collect_expr_fts_specs(
                e,
                &def,
                &indexes,
                default_bm25,
                &mut all_match_specs,
                &mut all_bm25_specs,
            )?;
        }
    }

    let is_agg = !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|it| match it {
            SelectItem::Agg { .. } => true,
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Agg { .. } => true,
            OrderTarget::Expr(e) => expr_contains_agg(e),
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => false,
        });

    if select
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::QualifiedWildcard(q) if q != &qualifier))
    {
        return Ok(None);
    }
    let has_wildcard = select
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)));
    let mut needed_set: BTreeSet<ColumnId> = BTreeSet::new();
    if has_wildcard {
        for (cid, _) in def.live_columns() {
            needed_set.insert(cid);
        }
    } else {
        let mut refs: Vec<ColRef> = Vec::new();
        for item in &select.items {
            match item {
                SelectItem::Column { col, .. } => refs.push(col.clone()),
                SelectItem::Agg { col: Some(c), .. } => refs.push(c.clone()),
                SelectItem::Expr { expr, .. } => collect_non_fts_cols(expr, &mut refs),
                SelectItem::Wildcard
                | SelectItem::QualifiedWildcard(_)
                | SelectItem::Agg { col: None, .. } => {}
            }
        }
        if let Some(pf) = &post_filter {
            collect_non_fts_cols(pf, &mut refs);
        }
        let full_meta: Vec<(String, DataType)> = def
            .live_columns()
            .map(|(_, c)| (c.name.clone(), c.data_type))
            .collect();
        let full_quals = vec![qualifier.clone(); full_meta.len()];
        let effective_group_by = expand_group_by_aliases(select, &full_meta, &full_quals);
        for g in &effective_group_by {
            collect_non_fts_cols(g, &mut refs);
        }
        if let Some(h) = &select.having {
            let output_aliases: Vec<&str> = select
                .items
                .iter()
                .filter_map(|it| match it {
                    SelectItem::Column { alias: Some(a), .. }
                    | SelectItem::Agg { alias: Some(a), .. }
                    | SelectItem::Expr { alias: Some(a), .. } => Some(a.as_str()),
                    _ => None,
                })
                .collect();
            let mut having_refs = Vec::new();
            collect_non_fts_cols(h, &mut having_refs);
            for c in having_refs {
                if c.table.is_none()
                    && def.live_column_named(&c.column).is_none()
                    && output_aliases.iter().any(|&a| a == c.column)
                {
                    continue;
                }
                refs.push(c);
            }
        }
        for o in &select.order_by {
            match &o.target {
                OrderTarget::Col(c) => {
                    // Could be an output alias; resolve against table only if present.
                    if def.live_column_named(&c.column).is_some() {
                        refs.push(c.clone());
                    }
                }
                OrderTarget::Agg { col: Some(c), .. } => refs.push(c.clone()),
                OrderTarget::Expr(e) => collect_non_fts_cols(e, &mut refs),
                OrderTarget::Ordinal(_) | OrderTarget::Agg { col: None, .. } => {}
            }
        }
        for c in &refs {
            if let Some(t) = &c.table
                && t != &qualifier
            {
                return Err(invalid(format!("unknown table qualifier {t:?}")));
            }
            let cid = def
                .live_column_named(&c.column)
                .ok_or_else(|| Error::UnknownColumnName {
                    name: c.column.clone(),
                })?;
            needed_set.insert(cid);
        }
    }

    // Always fetch at least one live column so `fetch_rows_columns` enforces snapshot visibility
    // even for `SELECT COUNT(*) FROM t WHERE fts_match(...)`.
    if needed_set.is_empty()
        && let Some((first_cid, _)) = def.live_columns().next()
    {
        needed_set.insert(first_cid);
    }

    let needed_cols: Vec<ColumnId> = needed_set.into_iter().collect();
    let needed_meta: Vec<(String, DataType)> = needed_cols
        .iter()
        .map(|cid| {
            let col = &def.columns[cid.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();
    const TOP_K_BM25_MAX_ASK: usize = 4_096;
    let top_k_bm25 = if !null_where_fts
        && where_fts.len() == 1
        && post_filter.is_none()
        && !is_agg
        && !select.distinct
        && !select.order_by.is_empty()
        && let Some(lim) = select.limit
        && select.offset.unwrap_or(0).saturating_add(lim) <= TOP_K_BM25_MAX_ASK
        && order_matches_bm25_desc(&select.order_by[0], select, &def, &indexes, &where_fts[0])
        && let Some(resolved) = resolve_tie_keys(&select.order_by[1..], select, &def, &qualifier)
    {
        Some(TopKBm25Plan {
            spec: where_fts[0].clone(),
            limit: lim,
            offset: select.offset.unwrap_or(0),
            tie_keys: resolved.tie_keys,
            tie_cols: resolved.tie_cols,
            tie_meta: resolved.tie_meta,
            tie_quals: resolved.tie_quals,
        })
    } else {
        None
    };

    let needed_quals = vec![qualifier; needed_cols.len()];

    Ok(Some(FtsSelectPlan {
        table_id,
        def,
        indexes,
        where_fts,
        null_where_fts,
        default_spec,
        post_filter,
        all_match_specs,
        all_bm25_specs,
        needed_cols,
        needed_meta,
        needed_quals,
        is_agg,
        top_k_bm25,
    }))
}

/// Returns the `EXPLAIN` plan text for a single-table SQL FTS query, or `None` if `select` does
/// not reference FTS functions.
pub(super) fn explain_fts_select(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Option<String>> {
    let Some(plan) = plan_fts_select(reader, select)? else {
        return Ok(None);
    };
    Ok(Some(plan.plan_line()))
}

/// Evaluates an FTS expression (`FTS_MATCH`, `FTS_MATCH_COLS`, `BM25`) for a specific `row_id`.
fn eval_fts_override(
    expr: &SqlExpr,
    row_id: RowId,
    plan: &FtsSelectPlan,
    match_sets: &HashMap<FtsSpec, Candidates>,
    bm25_maps: &HashMap<FtsSpec, HashMap<RowId, f32>>,
) -> Option<Value> {
    if let Ok(Some(opt)) = parse_fts_match_call(expr, &plan.def, &plan.indexes) {
        let hit = match opt {
            Some(spec) => match_sets
                .get(&spec)
                .is_some_and(|c| c.contains(row_id.sequence)),
            None => false,
        };
        return Some(Value::Bool(hit));
    }
    let default_bm25 = match &plan.default_spec {
        Some(spec) => DefaultBm25::Spec(spec),
        None if plan.null_where_fts && plan.where_fts.is_empty() => DefaultBm25::NullQuery,
        None => DefaultBm25::None,
    };
    if let Ok(Some(opt)) = parse_bm25_call(expr, &plan.def, &plan.indexes, default_bm25) {
        let score = match opt {
            Some(spec) => bm25_maps
                .get(&spec)
                .and_then(|m| m.get(&row_id))
                .copied()
                .unwrap_or(0.0),
            None => 0.0,
        };
        return Some(Value::float(f64::from(score)));
    }
    None
}

/// Tries to select the first `need` rows from `tied` (all sharing the same BM25 `cutoff`) in exact
/// `tk.tie_keys` order by walking either the table's primary key (`key_entries_within`) or a
/// readable ordered secondary index (`index_entries_within_range`) without fetching rejected rows.
fn try_walk_tied_via_index(
    reader: &impl Reader,
    plan: &FtsSelectPlan,
    tk: &TopKBm25Plan,
    tied: &[(RowId, f32)],
    cutoff: f32,
    need: usize,
) -> Result<Option<Vec<(RowId, f32)>>> {
    // Small tie groups are cheaper to hydrate via one projected multi_get than an index walk.
    if tied.len() <= need.saturating_mul(2).max(64) || tk.tie_keys.is_empty() {
        return Ok(None);
    }
    let Some(table_rows) = reader.table_rows_estimate(plan.table_id) else {
        return Ok(None);
    };
    if table_rows == 0 {
        return Ok(None);
    }
    let kept = tied.len() as u64;
    let expected = (need as u64).saturating_mul(table_rows) / kept.max(1);
    if expected > kept.saturating_mul(4) {
        return Ok(None);
    }
    let bound = usize::try_from(
        expected
            .saturating_mul(4)
            .max(4_096)
            .min(kept.saturating_mul(4).max(4_096)),
    )
    .unwrap_or(usize::MAX);

    let is_plain_col = |cid: ColumnId| {
        let col = &plan.def.columns[cid.index()];
        !col.nullable && col.data_type != DataType::Float64
    };

    let mut allowed_guard = crate::budget::BudgetGuard::new();
    let mut build_allowed = || -> Result<Candidates> {
        if crate::budget::metered() {
            allowed_guard.reserve(tied.len().saturating_mul(std::mem::size_of::<u64>()))?;
        }
        Ok(
            if tied.windows(2).all(|w| w[0].0.sequence < w[1].0.sequence) {
                Candidates::from_sorted(tied.iter().map(|&(id, _)| id.sequence))
            } else {
                let mut seqs: Vec<u64> = tied.iter().map(|&(id, _)| id.sequence).collect();
                seqs.sort_unstable();
                seqs.dedup();
                Candidates::from_sorted(seqs)
            },
        )
    };

    // 1. Primary key walk (`id ASC` / `id DESC`, or uniform-direction composite PK).
    let pk = &plan.def.primary_key;
    if !pk.is_empty() && pk.iter().copied().all(is_plain_col) {
        let mut matched_pk = 0usize;
        let mut pk_desc: Option<bool> = None;
        for (idx, (expr, order)) in tk.tie_keys.iter().enumerate() {
            if idx >= pk.len() {
                break;
            }
            let TieKeyExpr::Col(cid) = *expr else {
                break;
            };
            if cid != pk[idx] {
                break;
            }
            let d = order.is_desc();
            if pk_desc.is_some_and(|prev| prev != d) {
                matched_pk = 0;
                break;
            }
            pk_desc = Some(d);
            matched_pk += 1;
        }
        // Valid when the full PK is matched (unique -> trailing keys cannot fire) or every tie key
        // is covered by the PK prefix.
        if matched_pk > 0 && (matched_pk == pk.len() || matched_pk == tk.tie_keys.len()) {
            let desc = pk_desc.unwrap_or(false);
            let allowed = build_allowed()?;
            if let Some(ids) =
                reader.key_entries_within(plan.table_id, desc, need, &allowed, bound)?
            {
                return Ok(Some(ids.into_iter().map(|id| (id, cutoff)).collect()));
            }
        }
    }

    // 2. Ordered secondary index covering all trailing tie-breaker columns.
    let mut col_orders: Vec<(ColumnId, Order)> = Vec::with_capacity(tk.tie_keys.len());
    for (expr, order) in &tk.tie_keys {
        let TieKeyExpr::Col(cid) = *expr else {
            return Ok(None);
        };
        if !is_plain_col(cid) {
            return Ok(None);
        }
        col_orders.push((cid, *order));
    }
    let mut allowed: Option<Candidates> = None;
    for idx in &plan.indexes {
        if !idx.is_ordered() || !reader.index_readable(idx.id) {
            continue;
        }
        let Some(reverse) = crate::plan::match_ordered_direction(&plan.def, idx, 0, &col_orders)
        else {
            continue;
        };
        if allowed.is_none() {
            allowed = Some(build_allowed()?);
        }
        let set = allowed.as_ref().expect("populated above");
        if let Some(mut entries) = reader.index_entries_within_range(
            idx.id,
            &KeyRange::all(),
            reverse,
            need,
            col_orders.len(),
            set,
            bound,
        )? {
            entries.truncate(need);
            return Ok(Some(
                entries.into_iter().map(|(_, id)| (id, cutoff)).collect(),
            ));
        }
    }

    Ok(None)
}

/// Fetches only `tk.tie_cols` for `rows`, evaluates `tk.tie_keys`, and returns the best `take`
/// `(RowId, score)` pairs ordered by `(score DESC [if compare_score], tie_keys..., RowId ASC)`.
fn select_by_tie_keys(
    reader: &impl Reader,
    plan: &FtsSelectPlan,
    tk: &TopKBm25Plan,
    rows: &[(RowId, f32)],
    compare_score: bool,
    take: usize,
) -> Result<Vec<(RowId, f32)>> {
    if rows.is_empty() || take == 0 {
        return Ok(Vec::new());
    }
    let take = take.min(rows.len());
    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };
    let no_fts = |_: &SqlExpr| -> Option<Value> { None };

    // Constant-only tie-breakers require no table fetch; evaluate once for validation.
    if tk.tie_cols.is_empty() {
        let no_col = |c: &ColRef| -> Result<Value> {
            Err(Error::UnknownColumnName {
                name: c.column.clone(),
            })
        };
        for (expr, _) in &tk.tie_keys {
            if let TieKeyExpr::Expr(e) = expr {
                let v = eval_sql_expr_with(e, &no_col, &no_agg, &no_fts)?;
                if matches!(v, Value::Json(_)) {
                    return Err(invalid("ORDER BY on Json"));
                }
            }
        }
        return Ok(rows[..take].to_vec());
    }

    let col_pos: Vec<Option<usize>> = tk
        .tie_keys
        .iter()
        .map(|(expr, _)| match expr {
            TieKeyExpr::Col(cid) => tk.tie_cols.iter().position(|c| c == cid),
            TieKeyExpr::Expr(_) => None,
        })
        .collect();

    let metered = crate::budget::metered();
    let mut key_guard = crate::budget::BudgetGuard::new();
    if metered {
        let per_row = std::mem::size_of::<RowId>() * 3
            + std::mem::size_of::<f32>() * 2
            + std::mem::size_of::<Vec<Value>>()
            + std::mem::size_of::<usize>()
            + 24;
        key_guard.reserve(rows.len().saturating_mul(per_row))?;
    }
    let mut score_by_id: HashMap<RowId, f32> = HashMap::with_capacity(rows.len());
    let mut sorted_ids: Vec<RowId> = Vec::with_capacity(rows.len());
    for &(id, score) in rows {
        score_by_id.insert(id, score);
        sorted_ids.push(id);
    }
    sorted_ids.sort_unstable();
    sorted_ids.dedup();

    let mut out_items: Vec<(RowId, f32)> = Vec::with_capacity(sorted_ids.len());
    let mut all_keys: Vec<Vec<Value>> = Vec::with_capacity(sorted_ids.len());
    let mut pending_bytes = 0usize;

    for chunk in sorted_ids.chunks(4096) {
        crate::budget::check_cancel()?;
        // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
        let batch = reader.fetch_rows_columns(plan.table_id, chunk, &tk.tie_cols)?;
        crate::budget::charge_batch(&batch);
        crate::budget::check()?;
        for ri in 0..batch.len() {
            if ri & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let row_id = batch.row_ids[ri];
            let Some(&score) = score_by_id.get(&row_id) else {
                continue;
            };
            let resolve_col = |c: &ColRef| -> Result<Value> {
                let idx = resolve_col_in_meta(c, &tk.tie_meta, &tk.tie_quals)?;
                Ok(batch.columns[idx].get(ri))
            };
            let mut keys = Vec::with_capacity(tk.tie_keys.len());
            for (ki, (expr, _)) in tk.tie_keys.iter().enumerate() {
                let v = match (expr, col_pos[ki]) {
                    (TieKeyExpr::Col(_), Some(pos)) => batch.columns[pos].get(ri),
                    (TieKeyExpr::Expr(e), _) => {
                        eval_sql_expr_with(e, &resolve_col, &no_agg, &no_fts)?
                    }
                    _ => unreachable!("Col always present in tie_cols"),
                };
                if matches!(v, Value::Json(_)) {
                    return Err(invalid("ORDER BY on Json"));
                }
                keys.push(v);
            }
            if metered {
                pending_bytes += std::mem::size_of::<Vec<Value>>()
                    + keys.iter().map(crate::budget::value_bytes).sum::<usize>()
                    + 16;
                if pending_bytes >= 64 * 1024 {
                    key_guard.reserve(pending_bytes)?;
                    pending_bytes = 0;
                }
            }
            out_items.push((row_id, score));
            all_keys.push(keys);
        }
    }
    if metered && pending_bytes > 0 {
        key_guard.reserve(pending_bytes)?;
    }

    if out_items.is_empty() {
        return Ok(Vec::new());
    }
    reconcile_sort_keys(&mut all_keys, tk.tie_keys.len())?;

    let cmp = |&ai: &usize, &bi: &usize| -> Ordering {
        if compare_score {
            let s_ord = out_items[bi].1.total_cmp(&out_items[ai].1);
            if s_ord != Ordering::Equal {
                return s_ord;
            }
        }
        for (ki, (_, order)) in tk.tie_keys.iter().enumerate() {
            let ord = cmp_order_val(&all_keys[ai][ki], &all_keys[bi][ki], *order);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        out_items[ai].0.cmp(&out_items[bi].0)
    };

    let mut order_idx: Vec<usize> = (0..out_items.len()).collect();
    let keep = take.min(order_idx.len());
    if keep < order_idx.len() {
        order_idx.select_nth_unstable_by(keep - 1, cmp);
        order_idx.truncate(keep);
    }
    order_idx.sort_by(cmp);

    Ok(order_idx.into_iter().map(|i| out_items[i]).collect())
}

/// Resolves the exact `[offset..offset+limit]` page of `(RowId, score)` pairs for a Top-K BM25
/// query with trailing `ORDER BY` tie-breakers.
fn resolve_top_k_page_with_ties(
    reader: &impl Reader,
    plan: &FtsSelectPlan,
    tk: &TopKBm25Plan,
) -> Result<Vec<(RowId, f32)>> {
    let ask = tk.offset.saturating_add(tk.limit);
    let scored =
        reader.fts_rank_scored_with_ties(&tk.spec.index_name, &tk.spec.query, None, ask)?;
    let mut scored_guard = crate::budget::BudgetGuard::new();
    if crate::budget::metered() {
        scored_guard.reserve(
            scored
                .len()
                .saturating_mul(std::mem::size_of::<(RowId, f32)>()),
        )?;
    }
    if scored.is_empty() || tk.offset >= scored.len() {
        return Ok(Vec::new());
    }

    if scored.len() <= ask {
        // Every matching document in the table is already in `scored` (<= ask rows).
        let has_score_tie = scored
            .windows(2)
            .any(|w| w[0].1.to_bits() == w[1].1.to_bits());
        let ordered = if has_score_tie {
            select_by_tie_keys(reader, plan, tk, &scored, true, scored.len())?
        } else {
            scored
        };
        let end = ordered.len().min(ask);
        return Ok(if tk.offset >= end {
            Vec::new()
        } else {
            ordered[tk.offset..end].to_vec()
        });
    }

    let cutoff = scored[ask - 1].1;
    let cutoff_bits = cutoff.to_bits();
    let split = scored
        .iter()
        .position(|&(_, s)| s.to_bits() == cutoff_bits)
        .unwrap_or(ask - 1);
    let above_slice = &scored[..split];
    let tied_slice = &scored[split..];
    let need_from_ties = ask - above_slice.len();

    let mut page_all = if above_slice.len() >= 2
        && above_slice
            .windows(2)
            .any(|w| w[0].1.to_bits() == w[1].1.to_bits())
    {
        select_by_tie_keys(reader, plan, tk, above_slice, true, above_slice.len())?
    } else {
        above_slice.to_vec()
    };

    let winning_ties = if let Some(walked) =
        try_walk_tied_via_index(reader, plan, tk, tied_slice, cutoff, need_from_ties)?
    {
        walked
    } else {
        select_by_tie_keys(reader, plan, tk, tied_slice, false, need_from_ties)?
    };
    page_all.extend(winning_ties);

    let end = page_all.len().min(ask);
    Ok(if tk.offset >= end {
        Vec::new()
    } else {
        page_all[tk.offset..end].to_vec()
    })
}

/// Executes a single-table SQL query containing `fts_match`, `MATCH ... AGAINST`, or `bm25`,
/// returning `Ok(None)` if `select` does not contain any FTS expressions.
#[allow(clippy::too_many_lines)]
pub(super) fn try_exec_fts_select(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Option<ResultSet>> {
    let crate::plan::optimizer::SqlPhysicalPlan::FtsPushdown { plan } =
        crate::plan::optimizer::optimize_sql_physical(
            reader,
            select,
            crate::plan::optimizer::OptimizeTarget::Fts,
            false,
        )?
    else {
        return Ok(None);
    };
    super::record_analyze_plan(plan.plan_line());

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };

    // Fast path 0: NULL query in WHERE FTS conjunct -> 0 matching rows.
    if plan.null_where_fts {
        if plan.is_agg {
            return exec_fts_agg_from_batches(
                reader,
                select,
                &plan,
                &HashMap::new(),
                &HashMap::new(),
                std::iter::empty(),
            )
            .map(Some);
        }
        let meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;
        return Ok(Some(ResultSet::new(meta, Vec::new())));
    }

    // Fast path 1: `WHERE fts_match(...) ORDER BY bm25(...) DESC [, tie_breakers...] LIMIT L [OFFSET O]`
    // Uses Block-Max WAND directly and fetches full projected columns only for the L output rows.
    if let Some(ref tk) = plan.top_k_bm25 {
        if tk.limit == 0 {
            let meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;
            return Ok(Some(ResultSet::new(meta, Vec::new())));
        }
        let metered = crate::budget::metered();
        let page: Vec<(RowId, f32)> = if tk.tie_keys.is_empty() {
            let ask = tk.offset.saturating_add(tk.limit);
            let scored = reader.fts_rank_scored(&tk.spec.index_name, &tk.spec.query, None, ask)?;
            let mut scored_guard = crate::budget::BudgetGuard::new();
            if metered {
                scored_guard.reserve(
                    scored
                        .len()
                        .saturating_mul(std::mem::size_of::<(RowId, f32)>()),
                )?;
            }
            if tk.offset >= scored.len() {
                Vec::new()
            } else {
                scored[tk.offset..scored.len().min(ask)].to_vec()
            }
        } else {
            resolve_top_k_page_with_ties(reader, &plan, tk)?
        };
        if page.is_empty() {
            let meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;
            return Ok(Some(ResultSet::new(meta, Vec::new())));
        }

        let mut page_guard = crate::budget::BudgetGuard::new();
        if metered {
            page_guard.reserve(
                page.len()
                    .saturating_mul(std::mem::size_of::<(RowId, f32)>() + 24),
            )?;
        }

        let spec = &tk.spec;
        let mut match_sets: HashMap<FtsSpec, Candidates> = HashMap::new();
        let mut page_bm = Candidates::new();
        let mut score_map = HashMap::with_capacity(page.len());
        for &(id, score) in &page {
            page_bm.insert(id.sequence);
            score_map.insert(id, score);
        }
        match_sets.insert(spec.clone(), page_bm);
        for extra in &plan.all_match_specs {
            if extra != spec {
                let within = match_sets.get(spec);
                let hits = reader.fts_search(&extra.index_name, &extra.query, within, 0)?;
                match_sets.insert(extra.clone(), hits.matched);
            }
        }
        let mut bm25_maps = HashMap::new();
        bm25_maps.insert(spec.clone(), score_map);
        for extra in &plan.all_bm25_specs {
            if extra != spec {
                let within = match_sets.get(spec);
                let s =
                    reader.fts_rank_scored(&extra.index_name, &extra.query, within, page.len())?;
                bm25_maps.insert(extra.clone(), s.into_iter().collect());
            }
        }

        let meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;
        let mut pending_bytes = 0usize;
        let mut out_rows = Vec::with_capacity(page.len());
        const TOP_K_FETCH_CHUNK: usize = 256;
        for page_chunk in page.chunks(TOP_K_FETCH_CHUNK) {
            crate::budget::check_cancel()?;
            let mut chunk_ids: Vec<RowId> = page_chunk.iter().map(|(id, _)| *id).collect();
            chunk_ids.sort_unstable();
            chunk_ids.dedup();
            // whole-read: a chunk of at most 256 page ids, cancellation polled per chunk.
            let batch = reader.fetch_rows_columns(plan.table_id, &chunk_ids, &plan.needed_cols)?;
            let mut batch_guard = crate::budget::BudgetGuard::new();
            if metered {
                batch_guard.reserve(crate::budget::batch_bytes(&batch))?;
            }
            let id_to_row: HashMap<RowId, usize> = batch
                .row_ids
                .iter()
                .enumerate()
                .map(|(i, &id)| (id, i))
                .collect();

            for (row_idx, &(row_id, _)) in page_chunk.iter().enumerate() {
                if row_idx & 0x3f == 0 {
                    crate::budget::check_cancel()?;
                }
                let Some(&ri) = id_to_row.get(&row_id) else {
                    continue;
                };
                let resolve_col = |c: &ColRef| -> Result<Value> {
                    let idx = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)?;
                    Ok(batch.columns[idx].get(ri))
                };
                let resolve_fts =
                    |e: &SqlExpr| eval_fts_override(e, row_id, &plan, &match_sets, &bm25_maps);
                let mut out_row = Vec::new();
                for item in &select.items {
                    match item {
                        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                            for ci in 0..plan.needed_meta.len() {
                                out_row.push(batch.columns[ci].get(ri));
                            }
                        }
                        SelectItem::Column { col, .. } => {
                            let idx =
                                resolve_col_in_meta(col, &plan.needed_meta, &plan.needed_quals)?;
                            out_row.push(batch.columns[idx].get(ri));
                        }
                        SelectItem::Agg { .. } => {
                            return Err(invalid("unexpected aggregate in non-aggregate query"));
                        }
                        SelectItem::Expr { expr, .. } => {
                            let val =
                                eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_fts)?;
                            out_row.push(val);
                        }
                    }
                }
                if metered {
                    pending_bytes += std::mem::size_of::<Vec<Value>>()
                        + out_row
                            .iter()
                            .map(crate::budget::value_bytes)
                            .sum::<usize>();
                    if pending_bytes >= 64 * 1024 {
                        crate::budget::charge_checked(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                out_rows.push(out_row);
            }
        }
        if metered && pending_bytes > 0 {
            crate::budget::charge_checked(pending_bytes)?;
        }

        return Ok(Some(rows_to_result_set(meta, out_rows)?));
    }

    // General FTS pushdown path: resolve all match sets + BM25 score maps.
    let mut match_sets: HashMap<FtsSpec, Candidates> = HashMap::new();
    for spec in &plan.all_match_specs {
        let hits = reader.fts_search(&spec.index_name, &spec.query, None, 0)?;
        match_sets.insert(spec.clone(), hits.matched);
    }

    let where_matched: Option<Candidates> = if plan.where_fts.is_empty() {
        None
    } else {
        let mut iter = plan.where_fts.iter();
        let first = iter.next().expect("non-empty");
        let mut acc = match_sets.get(first).cloned().unwrap_or_default();
        for s in iter {
            if acc.is_empty() {
                break;
            }
            if let Some(bm) = match_sets.get(s) {
                acc = acc.and(bm);
            } else {
                acc = Candidates::new();
            }
        }
        Some(acc)
    };

    let mut fts_guard = crate::budget::BudgetGuard::new();
    let mut bm25_maps: HashMap<FtsSpec, HashMap<RowId, f32>> = HashMap::new();
    for spec in &plan.all_bm25_specs {
        crate::budget::check_cancel()?;
        let within = where_matched.as_ref();
        let limit = match within {
            Some(bm) => usize::try_from(bm.len()).unwrap_or(usize::MAX),
            None => usize::MAX,
        };
        if limit == 0 {
            bm25_maps.insert(spec.clone(), HashMap::new());
        } else {
            let scored = reader.fts_rank_scored(&spec.index_name, &spec.query, within, limit)?;
            if crate::budget::metered() {
                fts_guard.reserve(scored.len() * 32)?;
            }
            bm25_maps.insert(spec.clone(), scored.into_iter().collect());
        }
    }

    // Stream either matched RowIds in 4096-row chunks (when WHERE has an FTS conjunct) or
    // table_columns (when FTS appears only in SELECT / OR / NOT).
    let mut batch_guard = crate::budget::BudgetGuard::new();
    let batches: Vec<rizzdb_core::Batch> = if let Some(ref matched) = where_matched {
        let mut out = Vec::new();
        let mut chunk_ids: Vec<RowId> = Vec::with_capacity(4096);
        for seq in matched.iter() {
            chunk_ids.push(RowId::new(seq));
            if chunk_ids.len() >= 4096 {
                crate::budget::check_cancel()?;
                // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                let b = reader.fetch_rows_columns(plan.table_id, &chunk_ids, &plan.needed_cols)?;
                let extra = if batch_guard.metered() {
                    crate::budget::columns_bytes(&b.columns, b.len()) + b.len() * 8
                } else {
                    0
                };
                crate::budget::VecAllocExt::try_push_budgeted(
                    &mut out,
                    b,
                    extra,
                    &mut batch_guard,
                )?;
                chunk_ids.clear();
            }
        }
        if !chunk_ids.is_empty() {
            crate::budget::check_cancel()?;
            // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
            let b = reader.fetch_rows_columns(plan.table_id, &chunk_ids, &plan.needed_cols)?;
            let extra = if batch_guard.metered() {
                crate::budget::columns_bytes(&b.columns, b.len()) + b.len() * 8
            } else {
                0
            };
            crate::budget::VecAllocExt::try_push_budgeted(&mut out, b, extra, &mut batch_guard)?;
        }
        out
    } else {
        let mut out = Vec::new();
        for b in reader.table_columns(plan.table_id, &plan.needed_cols, &[])? {
            crate::budget::check_cancel()?;
            let b = b?;
            let extra = if batch_guard.metered() {
                crate::budget::columns_bytes(&b.columns, b.len()) + b.len() * 8
            } else {
                0
            };
            crate::budget::VecAllocExt::try_push_budgeted(&mut out, b, extra, &mut batch_guard)?;
        }
        out
    };

    if plan.is_agg {
        let res = exec_fts_agg_from_batches(
            reader,
            select,
            &plan,
            &match_sets,
            &bm25_maps,
            batches.into_iter(),
        )?;
        drop(batch_guard);
        drop(fts_guard);
        return Ok(Some(res));
    }

    let eval_order_keys = !select.order_by.is_empty();
    let early_stop_at = if !eval_order_keys && !select.distinct {
        select
            .limit
            .map(|l| select.offset.unwrap_or(0).saturating_add(l))
    } else {
        None
    };

    let mut meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;

    if early_stop_at != Some(0) {
        'batches: for batch in &batches {
            crate::budget::check_cancel()?;
            for ri in 0..batch.len() {
                if ri & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                let row_id = batch.row_ids[ri];
                let resolve_col = |c: &ColRef| -> Result<Value> {
                    let idx = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)?;
                    Ok(batch.columns[idx].get(ri))
                };
                let resolve_fts =
                    |e: &SqlExpr| eval_fts_override(e, row_id, &plan, &match_sets, &bm25_maps);
                if let Some(pf) = plan.post_filter.as_ref()
                    && !super::expr_eval::expect_bool_condition(
                        eval_sql_expr_with(pf, &resolve_col, &no_agg, &resolve_fts)?,
                        "WHERE",
                    )?
                {
                    continue;
                }
                let mut out_row = Vec::new();
                for item in &select.items {
                    match item {
                        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                            for ci in 0..plan.needed_meta.len() {
                                out_row.push(batch.columns[ci].get(ri));
                            }
                        }
                        SelectItem::Column { col, .. } => {
                            let idx =
                                resolve_col_in_meta(col, &plan.needed_meta, &plan.needed_quals)?;
                            out_row.push(batch.columns[idx].get(ri));
                        }
                        SelectItem::Agg { .. } => {
                            return Err(invalid("unexpected aggregate in non-aggregate query"));
                        }
                        SelectItem::Expr { expr, .. } => {
                            let val =
                                eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_fts)?;
                            out_row.push(val);
                        }
                    }
                }
                if eval_order_keys {
                    let keys = eval_row_order_keys(
                        &select.order_by,
                        &out_row,
                        &meta,
                        &resolve_col,
                        &no_agg,
                        &resolve_fts,
                    )?;
                    if metered {
                        pending_bytes += std::mem::size_of::<Vec<Value>>()
                            + keys.iter().map(crate::budget::value_bytes).sum::<usize>();
                    }
                    sort_keys.push(keys);
                }
                if metered {
                    pending_bytes += std::mem::size_of::<Vec<Value>>()
                        + out_row
                            .iter()
                            .map(crate::budget::value_bytes)
                            .sum::<usize>();
                    if pending_bytes >= 64 * 1024 {
                        crate::budget::charge_checked(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                out_rows.push(out_row);
                if early_stop_at.is_some_and(|stop| out_rows.len() >= stop) {
                    break 'batches;
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        crate::budget::charge_checked(pending_bytes)?;
    }
    drop(batches);
    drop(batch_guard);
    drop(bm25_maps);
    drop(fts_guard);

    super::expr_eval::validate_distinct_order_by(select, &meta)?;
    apply_post_ops_with_keys(
        &mut out_rows,
        eval_order_keys.then_some(sort_keys),
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    Ok(Some(rows_to_result_set(meta, out_rows)?))
}

fn exec_fts_agg_from_batches(
    reader: &impl Reader,
    select: &SelectStmt,
    plan: &FtsSelectPlan,
    match_sets: &HashMap<FtsSpec, Candidates>,
    bm25_maps: &HashMap<FtsSpec, HashMap<RowId, f32>>,
    batches: impl Iterator<Item = rizzdb_core::Batch>,
) -> Result<ResultSet> {
    let mut aggs: Vec<AggSpec> = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Agg { func, col, .. } => {
                let arg = col.clone().map(SqlExpr::Column);
                let spec = AggSpec::Std(*func, arg);
                if !aggs.contains(&spec) {
                    aggs.push(spec);
                }
            }
            SelectItem::Expr { expr, .. } => collect_aggs(expr, &mut aggs)?,
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) | SelectItem::Column { .. } => {
            }
        }
    }
    if let Some(h) = &select.having {
        collect_aggs(h, &mut aggs)?;
    }
    for o in &select.order_by {
        match &o.target {
            OrderTarget::Agg { func, col } => {
                let spec = AggSpec::Std(*func, col.clone().map(SqlExpr::Column));
                if !aggs.contains(&spec) {
                    aggs.push(spec);
                }
            }
            OrderTarget::Expr(e) => collect_aggs(e, &mut aggs)?,
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => {}
        }
    }
    let full_schema = build_scan_schema(reader, select)?;
    let full_quals: Vec<String> = full_schema.iter().map(|(q, _, _)| q.clone()).collect();
    let full_meta: Vec<(String, DataType)> =
        full_schema.into_iter().map(|(_, n, dt)| (n, dt)).collect();
    let effective_group_by = expand_group_by_aliases(select, &full_meta, &full_quals);

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("nested aggregate functions are not allowed"))
    };

    let mut group_map: HashMap<Vec<SqlSetValue>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();
    let mut key_buf: Vec<Value> = Vec::with_capacity(effective_group_by.len());
    let mut key_set_buf: Vec<SqlSetValue> = Vec::with_capacity(effective_group_by.len());
    let metered = crate::budget::metered();
    let mut agg_guard = crate::budget::BudgetGuard::new();

    for batch in batches {
        crate::budget::check_cancel()?;
        for ri in 0..batch.len() {
            if ri & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let row_id = batch.row_ids[ri];
            let resolve_col = |c: &ColRef| -> Result<Value> {
                let idx = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)?;
                Ok(batch.columns[idx].get(ri))
            };
            let resolve_fts =
                |e: &SqlExpr| eval_fts_override(e, row_id, plan, match_sets, bm25_maps);
            if let Some(pf) = plan.post_filter.as_ref()
                && !super::expr_eval::expect_bool_condition(
                    eval_sql_expr_with(pf, &resolve_col, &no_agg, &resolve_fts)?,
                    "WHERE",
                )?
            {
                continue;
            }
            key_buf.clear();
            key_set_buf.clear();
            for g in &effective_group_by {
                let v = eval_sql_expr_with(g, &resolve_col, &no_agg, &resolve_fts)?;
                if matches!(v, Value::Json(_)) {
                    return Err(invalid("GROUP BY on Json"));
                }
                key_set_buf.push(SqlSetValue(v.clone()));
                key_buf.push(v);
            }
            let gid = match group_map.get(&key_set_buf) {
                Some(&id) => id,
                None => {
                    let id = groups.len();
                    let states = aggs.iter().map(ExprAggState::new).collect();
                    let owned = key_buf.clone();
                    let kb: usize = if metered {
                        owned.iter().map(crate::budget::value_bytes).sum()
                    } else {
                        0
                    };
                    crate::budget::HashMapAllocExt::try_insert_budgeted(
                        &mut group_map,
                        key_set_buf.clone(),
                        id,
                        kb,
                        &mut agg_guard,
                    )?;
                    crate::budget::VecAllocExt::try_push_budgeted(
                        &mut groups,
                        (owned, states),
                        kb.saturating_add(aggs.len().saturating_mul(64)),
                        &mut agg_guard,
                    )?;
                    id
                }
            };
            let states = &mut groups[gid].1;
            for (state, spec) in states.iter_mut().zip(aggs.iter()) {
                match spec {
                    AggSpec::Std(_, None) => state.push_star(),
                    AggSpec::Std(_, Some(expr)) => {
                        let v = eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_fts)?;
                        state.push(v)?;
                    }
                    AggSpec::StringAgg { expr, delim, .. } => {
                        let v = eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_fts)?;
                        let d = eval_sql_expr_with(delim, &resolve_col, &no_agg, &resolve_fts)?;
                        state.push_string_agg(v, d)?;
                    }
                }
            }
        }
    }

    if groups.is_empty() && effective_group_by.is_empty() {
        let states = aggs.iter().map(ExprAggState::new).collect();
        groups.push((Vec::new(), states));
    }

    let mut agg_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (mut key, states) in groups {
        for state in states {
            key.push(state.finish()?);
        }
        agg_rows.push(key);
    }
    let agg_cols = build_agg_base_cols(
        &effective_group_by,
        &aggs,
        &plan.needed_meta,
        &plan.needed_quals,
        &agg_rows,
    );

    finish_agg_rows(select, &aggs, &agg_cols, &agg_rows, &effective_group_by)
}
