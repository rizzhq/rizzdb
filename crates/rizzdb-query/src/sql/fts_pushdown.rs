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
use crate::{AggFunc, Order};

use super::expr_eval::{
    cmp_order_val, eval_sql_expr_with, expr_contains_agg, reconcile_sort_keys, resolve_col_in_meta,
    select_item_name,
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
    pub(crate) def: std::sync::Arc<TableDef>,
    indexes: Vec<IndexDef>,
    where_fts: Vec<FtsSpec>,
    /// True when a `WHERE` FTS conjunct had a `NULL` query (always matches 0 rows).
    null_where_fts: bool,
    default_spec: Option<FtsSpec>,
    post_filter: Option<SqlExpr>,
    all_match_specs: Vec<FtsSpec>,
    all_bm25_specs: Vec<FtsSpec>,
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

/// The rows an FTS pushdown reads.
enum FtsRows {
    /// None (a `WHERE` FTS conjunct with a `NULL` query).
    Empty,
    /// The rows `WHERE`'s FTS conjuncts match.
    Matched(Candidates),
    /// A Block-Max WAND top-K page: `ids` ascending (the read order), `order` the page's rank
    /// order (the order the scan yields its rows in).
    Page { ids: Vec<RowId>, order: Vec<RowId> },
    /// Every row (FTS appears only outside `WHERE`'s conjuncts).
    All,
}

/// An FTS pushdown read as the pushdown table: `fetch_cols`, then one computed column per match
/// spec (`Bool`) and per BM25 spec (`Float64`).
struct FtsScan {
    table_id: TableId,
    base_len: usize,
    fetch_cols: Vec<ColumnId>,
    rows: FtsRows,
    match_specs: Vec<FtsSpec>,
    bm25_specs: Vec<FtsSpec>,
    match_sets: HashMap<FtsSpec, Candidates>,
    bm25_maps: HashMap<FtsSpec, HashMap<RowId, f32>>,
    _guard: crate::budget::BudgetGuard,
}

/// Rows fetched by id per read.
const FTS_FETCH_CHUNK: usize = 4096;

impl FtsScan {
    /// `b` (the fetched columns) with the computed columns appended.
    fn with_computed(&self, mut b: rizzdb_core::Batch) -> rizzdb_core::Batch {
        let n = b.row_ids.len();
        for spec in &self.match_specs {
            let set = self.match_sets.get(spec);
            let mut col = rizzdb_core::Column::with_capacity(DataType::Bool, n);
            for id in &b.row_ids {
                col.push(&Value::Bool(set.is_some_and(|c| c.contains(id.sequence))));
            }
            b.columns.push(col);
        }
        for spec in &self.bm25_specs {
            let scores = self.bm25_maps.get(spec);
            let mut col = rizzdb_core::Column::with_capacity(DataType::Float64, n);
            for id in &b.row_ids {
                let score = scores.and_then(|m| m.get(id)).copied().unwrap_or(0.0);
                col.push(&Value::float(f64::from(score)));
            }
            b.columns.push(col);
        }
        b
    }

    fn fetch<'r, R: Reader>(
        &'r self,
        reader: &'r R,
        ids: impl Iterator<Item = RowId> + 'r,
    ) -> crate::reader::Batches<'r> {
        let mut ids = ids.peekable();
        Box::new(std::iter::from_fn(move || {
            ids.peek()?;
            let chunk: Vec<RowId> = ids.by_ref().take(FTS_FETCH_CHUNK).collect();
            let fetch = || {
                crate::budget::check_cancel()?;
                // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                let b = reader.fetch_rows_columns(self.table_id, &chunk, &self.fetch_cols)?;
                Ok(self.with_computed(b))
            };
            Some(fetch())
        }))
    }
}

impl<R: Reader> super::subquery::virtual_reader::LazySource<R> for FtsScan {
    fn open<'r>(
        &'r self,
        reader: &'r R,
        columns: Vec<ColumnId>,
    ) -> Result<crate::reader::Batches<'r>> {
        let positions =
            super::pushdown::layout_positions(&columns, &self.fetch_cols, self.base_len)?;
        let batches: crate::reader::Batches<'r> = match &self.rows {
            FtsRows::Empty => Box::new(std::iter::empty()),
            FtsRows::Matched(set) => self.fetch(reader, set.iter().map(RowId::new)),
            FtsRows::Page { ids, order } => {
                // At most the page's limit (`TOP_K_BM25_MAX_ASK`) rows: one batch, reordered.
                let mut read: Option<rizzdb_core::Batch> = None;
                for b in self.fetch(reader, ids.iter().copied()) {
                    let b = b?;
                    match &mut read {
                        None => read = Some(b),
                        Some(dst) => {
                            let n = b.row_ids.len();
                            dst.row_ids.extend_from_slice(&b.row_ids);
                            for (col, src) in dst.columns.iter_mut().zip(&b.columns) {
                                col.append(src, 0..n);
                            }
                        }
                    }
                }
                match read {
                    None => Box::new(std::iter::empty()),
                    Some(b) => {
                        let at: HashMap<RowId, usize> = b
                            .row_ids
                            .iter()
                            .enumerate()
                            .map(|(i, id)| (*id, i))
                            .collect();
                        let rows: Vec<usize> =
                            order.iter().filter_map(|id| at.get(id).copied()).collect();
                        let batch = rizzdb_core::Batch {
                            row_ids: rows.iter().map(|&i| b.row_ids[i]).collect(),
                            columns: b.columns.iter().map(|c| c.gather(&rows)).collect(),
                        };
                        Box::new(std::iter::once(Ok(batch)))
                    }
                }
            }
            FtsRows::All => Box::new(
                reader
                    .table_columns(self.table_id, &self.fetch_cols, &[])?
                    .map(|b| b.map(|b| self.with_computed(b))),
            ),
        };
        Ok(super::pushdown::project(batches, positions))
    }
}

/// The FTS pushdown of `select`: `WHERE`'s FTS conjuncts select the rows (or Block-Max WAND
/// selects the top-K page of `ORDER BY bm25(...) DESC LIMIT k`), and every FTS call becomes a
/// computed column.
pub(super) fn pushdown<'a, R: Reader + 'a>(
    reader: &R,
    select: &SelectStmt,
) -> Result<Option<super::pushdown::Pushed<'a, R>>> {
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
    let Some(from) = select.from.as_ref() else {
        return Ok(None);
    };
    let qualifier = from.alias.clone().unwrap_or_else(|| from.name.clone());
    let n_match = plan.all_match_specs.len();
    let default_bm25 = match &plan.default_spec {
        Some(spec) => DefaultBm25::Spec(spec),
        None if plan.null_where_fts && plan.where_fts.is_empty() => DefaultBm25::NullQuery,
        None => DefaultBm25::None,
    };
    let mut rewritten = {
        let mut subst = |e: &SqlExpr| -> Result<Option<SqlExpr>> {
            if let Some(spec) = parse_fts_match_call(e, &plan.def, &plan.indexes)? {
                return Ok(Some(match spec {
                    Some(spec) => {
                        let i = plan.all_match_specs.iter().position(|s| *s == spec);
                        let i = i.ok_or_else(|| invalid("internal error: unplanned fts_match"))?;
                        super::pushdown::computed_ref(&qualifier, i)
                    }
                    None => SqlExpr::Literal(Value::Bool(false)),
                }));
            }
            if let Some(spec) = parse_bm25_call(e, &plan.def, &plan.indexes, default_bm25)? {
                return Ok(Some(match spec {
                    Some(spec) => {
                        let i = plan.all_bm25_specs.iter().position(|s| *s == spec);
                        let i = i.ok_or_else(|| invalid("internal error: unplanned bm25"))?;
                        super::pushdown::computed_ref(&qualifier, n_match + i)
                    }
                    None => SqlExpr::Literal(Value::float(0.0)),
                }));
            }
            Ok(None)
        };
        super::pushdown::rewrite_select(
            select,
            &plan.def,
            &qualifier,
            plan.post_filter.as_ref(),
            &mut subst,
        )?
    };
    let computed: Vec<DataType> = std::iter::repeat_n(DataType::Bool, n_match)
        .chain(std::iter::repeat_n(
            DataType::Float64,
            plan.all_bm25_specs.len(),
        ))
        .collect();
    let def = super::pushdown::overlay_def(&plan.def, &computed);
    let mut fetch_cols = super::pushdown::referenced_columns(&rewritten, &plan.def, &qualifier);
    // At least one column, so the read checks each row's visibility (`COUNT(*)`).
    if fetch_cols.is_empty()
        && let Some((first, _)) = plan.def.live_columns().next()
    {
        fetch_cols.push(first);
    }

    let mut guard = crate::budget::BudgetGuard::new();
    let mut match_sets: HashMap<FtsSpec, Candidates> = HashMap::new();
    let mut bm25_maps: HashMap<FtsSpec, HashMap<RowId, f32>> = HashMap::new();
    let mut rows_final = false;
    let rows = if plan.null_where_fts {
        FtsRows::Empty
    } else if let Some(tk) = &plan.top_k_bm25 {
        // Block-Max WAND picks the page `[offset, offset + limit)`; the rewritten statement
        // orders it again and skips no rows.
        rewritten.offset = None;
        let page = if tk.limit == 0 {
            Vec::new()
        } else if tk.tie_keys.is_empty() {
            let ask = tk.offset.saturating_add(tk.limit);
            let scored = reader.fts_rank_scored(&tk.spec.index_name, &tk.spec.query, None, ask)?;
            scored.get(tk.offset..).unwrap_or_default().to_vec()
        } else {
            resolve_top_k_page_with_ties(reader, &plan, tk)?
        };
        if guard.metered() {
            guard.reserve(
                page.len()
                    .saturating_mul(std::mem::size_of::<(RowId, f32)>() + 24),
            )?;
        }
        let mut page_set = Candidates::new();
        for &(id, _) in &page {
            page_set.insert(id.sequence);
        }
        for extra in &plan.all_match_specs {
            if *extra != tk.spec {
                let hits =
                    reader.fts_search(&extra.index_name, &extra.query, Some(&page_set), 0)?;
                match_sets.insert(extra.clone(), hits.matched);
            }
        }
        for extra in &plan.all_bm25_specs {
            if *extra != tk.spec {
                let s = reader.fts_rank_scored(
                    &extra.index_name,
                    &extra.query,
                    Some(&page_set),
                    page.len(),
                )?;
                bm25_maps.insert(extra.clone(), s.into_iter().collect());
            }
        }
        match_sets.insert(tk.spec.clone(), page_set);
        bm25_maps.insert(tk.spec.clone(), page.iter().copied().collect());
        let mut order: Vec<RowId> = Vec::with_capacity(page.len());
        for (id, _) in page {
            if !order.contains(&id) {
                order.push(id);
            }
        }
        let mut ids = order.clone();
        ids.sort_unstable();
        // The page holds exactly the rows of the statement's one `WHERE` conjunct (the top-K
        // plan requires it), in the statement's order: the match filter is already applied.
        rewritten.filter = None;
        rows_final = true;
        FtsRows::Page { ids, order }
    } else {
        for spec in &plan.all_match_specs {
            let hits = reader.fts_search(&spec.index_name, &spec.query, None, 0)?;
            match_sets.insert(spec.clone(), hits.matched);
        }
        let matched = if plan.where_fts.is_empty() {
            None
        } else {
            let mut acc: Option<Candidates> = None;
            for s in &plan.where_fts {
                let set = match_sets.get(s).cloned().unwrap_or_default();
                acc = Some(match acc {
                    Some(a) => a.and(&set),
                    None => set,
                });
            }
            acc
        };
        for spec in &plan.all_bm25_specs {
            crate::budget::check_cancel()?;
            let limit = match &matched {
                Some(m) => usize::try_from(m.len()).unwrap_or(usize::MAX),
                None => usize::MAX,
            };
            let scored = if limit == 0 {
                Vec::new()
            } else {
                reader.fts_rank_scored(&spec.index_name, &spec.query, matched.as_ref(), limit)?
            };
            if guard.metered() {
                guard.reserve(scored.len() * 32)?;
            }
            bm25_maps.insert(spec.clone(), scored.into_iter().collect());
        }
        match matched {
            Some(m) => FtsRows::Matched(m),
            None => FtsRows::All,
        }
    };
    let scan = FtsScan {
        table_id: plan.table_id,
        base_len: plan.def.columns.len(),
        fetch_cols,
        rows,
        match_specs: plan.all_match_specs.clone(),
        bm25_specs: plan.all_bm25_specs.clone(),
        match_sets,
        bm25_maps,
        _guard: guard,
    };
    Ok(Some(super::pushdown::Pushed {
        def,
        source: Box::new(scan),
        select: rewritten,
        plan_line: plan.plan_line(),
        rows_final,
    }))
}
