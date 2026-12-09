//! SQL Full-Text Search predicate (`fts_match`, `MATCH ... AGAINST`) and `bm25()` ranking
//! pushdown (`ADR-0052`).
//!
//! Pushes single-table `SELECT` queries referencing `FTS_MATCH`, `FTS_MATCH_COLS`, or `BM25`
//! directly onto [`Reader::fts_search`] / [`Reader::fts_rank_scored`] and projected
//! [`Reader::fetch_rows_columns`], avoiding full table scans whenever `WHERE` contains an FTS
//! conjunct and using Block-Max WAND top-K directly for `ORDER BY bm25(...) DESC LIMIT k`.

use std::collections::{BTreeSet, HashMap};

use rizzdb_core::{ColumnId, DataType, Error, IndexDef, Result, RowId, TableDef, TableId, Value};
use rizzdb_txn::RoaringBitmap;

use crate::reader::Reader;
use crate::{AggFunc, Order, ResultSet};

use super::expr_eval::{
    ExprAggState, apply_post_ops_with_keys, build_scan_schema, collect_aggs, default_agg_type,
    eval_row_order_keys, eval_sql_expr_with, expand_group_by_aliases, expr_contains_agg,
    finish_agg_rows, infer_empty_meta, resolve_col_in_meta, rows_to_result_set, select_item_name,
    value_data_type,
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
        | SqlExpr::ScalarSubquery(_) => false,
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
    let idx = indexes
        .iter()
        .find(|i| i.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| {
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
        | SqlExpr::ScalarSubquery(_) => {}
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
        | SqlExpr::ScalarSubquery(_) => {}
    }
}

/// Planned single-table SQL FTS query.
struct FtsSelectPlan {
    table_id: TableId,
    def: TableDef,
    indexes: Vec<IndexDef>,
    where_fts: Vec<FtsSpec>,
    /// True when a `WHERE` FTS conjunct had a `NULL` query (always matches 0 rows).
    null_where_fts: bool,
    default_spec: Option<FtsSpec>,
    post_filter: Option<SqlExpr>,
    all_match_specs: Vec<FtsSpec>,
    all_bm25_specs: Vec<FtsSpec>,
    needed_cols: Vec<ColumnId>,
    needed_meta: Vec<(String, DataType)>,
    needed_quals: Vec<String>,
    is_agg: bool,
    /// When `Some((spec, limit, offset))`, `ORDER BY bm25(...) DESC LIMIT limit [OFFSET offset]`
    /// can be answered directly by `Reader::fts_rank_scored` (Block-Max WAND).
    top_k_bm25: Option<(FtsSpec, usize, usize)>,
}

impl FtsSelectPlan {
    fn plan_line(&self) -> String {
        if let Some((ref spec, lim, off)) = self.top_k_bm25 {
            return format!(
                "FtsIndexScan {} query={:?} top_k={} offset={}",
                spec.index_name, spec.query, lim, off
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

/// Checks if `order` orders descending by a `BM25` expression matching `spec` (either directly,
/// by SELECT alias, or by 1-based ordinal).
fn order_matches_bm25_desc(
    order: &OrderItem,
    select: &SelectStmt,
    def: &TableDef,
    indexes: &[IndexDef],
    spec: &FtsSpec,
) -> bool {
    if order.order != Order::Desc {
        return false;
    }
    let check_expr = |e: &SqlExpr| -> bool {
        matches!(
            parse_bm25_call(e, def, indexes, DefaultBm25::Spec(spec)),
            Ok(Some(Some(ref s))) if s == spec
        )
    };
    match &order.target {
        OrderTarget::Expr(e) => check_expr(e),
        OrderTarget::Col(c) if c.table.is_none() => {
            select.items.iter().enumerate().any(|(i, item)| {
                select_item_name(item, i).eq_ignore_ascii_case(&c.column)
                    && matches!(item, SelectItem::Expr { expr, .. } if check_expr(expr))
            })
        }
        OrderTarget::Ordinal(ord) => ord
            .checked_sub(1)
            .and_then(|i| select.items.get(i))
            .is_some_and(|item| matches!(item, SelectItem::Expr { expr, .. } if check_expr(expr))),
        _ => false,
    }
}

fn plan_fts_select(reader: &impl Reader, select: &SelectStmt) -> Result<Option<FtsSelectPlan>> {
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

    let has_wildcard = select
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::Wildcard));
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
                SelectItem::Wildcard | SelectItem::Agg { col: None, .. } => {}
            }
        }
        if let Some(pf) = &post_filter {
            collect_non_fts_cols(pf, &mut refs);
        }
        for g in &select.group_by {
            collect_non_fts_cols(g, &mut refs);
        }
        if let Some(h) = &select.having {
            collect_non_fts_cols(h, &mut refs);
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
                && !t.eq_ignore_ascii_case(&qualifier)
                && !t.eq_ignore_ascii_case(&def.name)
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
    let needed_quals = vec![qualifier; needed_cols.len()];

    let top_k_bm25 = if !null_where_fts
        && where_fts.len() == 1
        && post_filter.is_none()
        && !is_agg
        && !select.distinct
        && select.order_by.len() == 1
        && let Some(lim) = select.limit
        && order_matches_bm25_desc(&select.order_by[0], select, &def, &indexes, &where_fts[0])
    {
        Some((where_fts[0].clone(), lim, select.offset.unwrap_or(0)))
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
    match_sets: &HashMap<FtsSpec, RoaringBitmap>,
    bm25_maps: &HashMap<FtsSpec, HashMap<RowId, f32>>,
) -> Option<Value> {
    if let Ok(Some(opt)) = parse_fts_match_call(expr, &plan.def, &plan.indexes) {
        let hit = match opt {
            Some(spec) => u32::try_from(row_id.sequence)
                .ok()
                .is_some_and(|d| match_sets.get(&spec).is_some_and(|bm| bm.contains(d))),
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

/// Executes a single-table SQL query containing `fts_match`, `MATCH ... AGAINST`, or `bm25`,
/// returning `Ok(None)` if `select` does not contain any FTS expressions.
#[allow(clippy::too_many_lines)]
pub(super) fn try_exec_fts_select(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Option<ResultSet>> {
    let Some(plan) = plan_fts_select(reader, select)? else {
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

    // Fast path 1: `WHERE fts_match(...) ORDER BY bm25(...) DESC LIMIT L [OFFSET O]`
    // Uses Block-Max WAND `fts_rank_scored` directly and fetches only the L output rows!
    if let Some((ref spec, lim, offset)) = plan.top_k_bm25 {
        if lim == 0 {
            let meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;
            return Ok(Some(ResultSet::new(meta, Vec::new())));
        }
        let ask = offset.saturating_add(lim);
        let scored = reader.fts_rank_scored(&spec.index_name, &spec.query, None, ask)?;
        let page = if offset >= scored.len() {
            &[][..]
        } else {
            &scored[offset..scored.len().min(ask)]
        };
        if page.is_empty() {
            let meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;
            return Ok(Some(ResultSet::new(meta, Vec::new())));
        }

        let mut sorted_ids: Vec<RowId> = page.iter().map(|(id, _)| *id).collect();
        sorted_ids.sort_unstable();
        sorted_ids.dedup();
        let batch = reader.fetch_rows_columns(plan.table_id, &sorted_ids, &plan.needed_cols)?;
        let id_to_row: HashMap<RowId, usize> = batch
            .row_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i))
            .collect();

        let mut match_sets = HashMap::new();
        let mut page_bm = RoaringBitmap::new();
        let mut score_map = HashMap::with_capacity(page.len());
        for &(id, score) in page {
            if let Ok(d) = u32::try_from(id.sequence) {
                page_bm.insert(d);
            }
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

        let mut out_rows = Vec::with_capacity(page.len());
        let mut out_meta: Option<Vec<(String, DataType)>> = None;
        for &(row_id, _) in page {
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
            let mut meta_builder = out_meta.is_none().then(Vec::new);
            for (i, item) in select.items.iter().enumerate() {
                match item {
                    SelectItem::Wildcard => {
                        for (ci, col_meta) in plan.needed_meta.iter().enumerate() {
                            out_row.push(batch.columns[ci].get(ri));
                            if let Some(mb) = meta_builder.as_mut() {
                                mb.push(col_meta.clone());
                            }
                        }
                    }
                    SelectItem::Column { col, alias } => {
                        let idx = resolve_col_in_meta(col, &plan.needed_meta, &plan.needed_quals)?;
                        out_row.push(batch.columns[idx].get(ri));
                        if let Some(mb) = meta_builder.as_mut() {
                            let name = alias
                                .clone()
                                .unwrap_or_else(|| plan.needed_meta[idx].0.clone());
                            mb.push((name, plan.needed_meta[idx].1));
                        }
                    }
                    SelectItem::Agg { .. } => {
                        return Err(invalid("unexpected aggregate in non-aggregate query"));
                    }
                    SelectItem::Expr { expr, alias } => {
                        let val = eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_fts)?;
                        if let Some(mb) = meta_builder.as_mut() {
                            let name = alias.clone().unwrap_or_else(|| select_item_name(item, i));
                            mb.push((name, value_data_type(&val).unwrap_or(DataType::Float64)));
                        }
                        out_row.push(val);
                    }
                }
            }
            if let Some(mb) = meta_builder {
                out_meta = Some(mb);
            }
            out_rows.push(out_row);
        }

        let meta = match out_meta {
            Some(m) => m,
            None => infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?,
        };
        return Ok(Some(rows_to_result_set(meta, out_rows)?));
    }

    // General FTS pushdown path: resolve all match sets + BM25 score maps.
    let mut match_sets: HashMap<FtsSpec, RoaringBitmap> = HashMap::new();
    for spec in &plan.all_match_specs {
        let hits = reader.fts_search(&spec.index_name, &spec.query, None, 0)?;
        match_sets.insert(spec.clone(), hits.matched);
    }

    let where_matched: Option<RoaringBitmap> = if plan.where_fts.is_empty() {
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
                acc &= bm;
            } else {
                acc.clear();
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
            Some(bm) => bm.len() as usize,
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
        for doc_id in matched.iter() {
            chunk_ids.push(RowId::new(u64::from(doc_id)));
            if chunk_ids.len() >= 4096 {
                crate::budget::check_cancel()?;
                let b = reader.fetch_rows_columns(plan.table_id, &chunk_ids, &plan.needed_cols)?;
                if crate::budget::metered() {
                    batch_guard
                        .reserve(crate::budget::columns_bytes(&b.columns, b.len()) + b.len() * 8)?;
                }
                out.push(b);
                chunk_ids.clear();
            }
        }
        if !chunk_ids.is_empty() {
            crate::budget::check_cancel()?;
            let b = reader.fetch_rows_columns(plan.table_id, &chunk_ids, &plan.needed_cols)?;
            if crate::budget::metered() {
                batch_guard
                    .reserve(crate::budget::columns_bytes(&b.columns, b.len()) + b.len() * 8)?;
            }
            out.push(b);
        }
        out
    } else {
        let mut out = Vec::new();
        for b in reader.table_columns(plan.table_id, &plan.needed_cols, &[])? {
            crate::budget::check_cancel()?;
            let b = b?;
            if crate::budget::metered() {
                batch_guard
                    .reserve(crate::budget::columns_bytes(&b.columns, b.len()) + b.len() * 8)?;
            }
            out.push(b);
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

    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let mut out_meta: Option<Vec<(String, DataType)>> = None;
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
                    && eval_sql_expr_with(pf, &resolve_col, &no_agg, &resolve_fts)?
                        != Value::Bool(true)
                {
                    continue;
                }
                let mut out_row = Vec::new();
                let mut meta_builder = out_meta.is_none().then(Vec::new);
                for (i, item) in select.items.iter().enumerate() {
                    match item {
                        SelectItem::Wildcard => {
                            for (ci, col_meta) in plan.needed_meta.iter().enumerate() {
                                out_row.push(batch.columns[ci].get(ri));
                                if let Some(mb) = meta_builder.as_mut() {
                                    mb.push(col_meta.clone());
                                }
                            }
                        }
                        SelectItem::Column { col, alias } => {
                            let idx =
                                resolve_col_in_meta(col, &plan.needed_meta, &plan.needed_quals)?;
                            out_row.push(batch.columns[idx].get(ri));
                            if let Some(mb) = meta_builder.as_mut() {
                                let name = alias
                                    .clone()
                                    .unwrap_or_else(|| plan.needed_meta[idx].0.clone());
                                mb.push((name, plan.needed_meta[idx].1));
                            }
                        }
                        SelectItem::Agg { .. } => {
                            return Err(invalid("unexpected aggregate in non-aggregate query"));
                        }
                        SelectItem::Expr { expr, alias } => {
                            let val =
                                eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_fts)?;
                            if let Some(mb) = meta_builder.as_mut() {
                                let name =
                                    alias.clone().unwrap_or_else(|| select_item_name(item, i));
                                mb.push((name, value_data_type(&val).unwrap_or(DataType::Float64)));
                            }
                            out_row.push(val);
                        }
                    }
                }
                if let Some(mb) = meta_builder {
                    out_meta = Some(mb);
                }
                if eval_order_keys {
                    let cur_meta = out_meta.as_deref().unwrap_or(&[]);
                    let keys = eval_row_order_keys(
                        &select.order_by,
                        &out_row,
                        cur_meta,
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

    let mut meta = match out_meta {
        Some(mut m) => {
            for (ci, (_, dt)) in m.iter_mut().enumerate() {
                if let Some(found) = out_rows.iter().find_map(|r| value_data_type(&r[ci])) {
                    *dt = found;
                }
            }
            m
        }
        None => infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?,
    };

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
    match_sets: &HashMap<FtsSpec, RoaringBitmap>,
    bm25_maps: &HashMap<FtsSpec, HashMap<RowId, f32>>,
    batches: impl Iterator<Item = rizzdb_core::Batch>,
) -> Result<ResultSet> {
    let mut aggs: Vec<(AggFunc, Option<SqlExpr>)> = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Agg { func, col, .. } => {
                let arg = col.clone().map(SqlExpr::Column);
                let pair = (*func, arg);
                if !aggs.contains(&pair) {
                    aggs.push(pair);
                }
            }
            SelectItem::Expr { expr, .. } => collect_aggs(expr, &mut aggs)?,
            SelectItem::Wildcard | SelectItem::Column { .. } => {}
        }
    }
    if let Some(h) = &select.having {
        collect_aggs(h, &mut aggs)?;
    }
    for o in &select.order_by {
        match &o.target {
            OrderTarget::Agg { func, col } => {
                let pair = (*func, col.clone().map(SqlExpr::Column));
                if !aggs.contains(&pair) {
                    aggs.push(pair);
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

    let mut group_map: HashMap<Vec<Value>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();
    let mut key_buf: Vec<Value> = Vec::with_capacity(effective_group_by.len());
    let metered = crate::budget::metered();
    let mut agg_guard = crate::budget::BudgetGuard::new();
    let mut pending_bytes = 0usize;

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
                && eval_sql_expr_with(pf, &resolve_col, &no_agg, &resolve_fts)? != Value::Bool(true)
            {
                continue;
            }
            key_buf.clear();
            for g in &effective_group_by {
                let v = eval_sql_expr_with(g, &resolve_col, &no_agg, &resolve_fts)?;
                if matches!(v, Value::Json(_)) {
                    return Err(invalid("GROUP BY on Json"));
                }
                key_buf.push(v);
            }
            let gid = match group_map.get(&key_buf) {
                Some(&id) => id,
                None => {
                    let id = groups.len();
                    let states = aggs.iter().map(|(f, _)| ExprAggState::new(*f)).collect();
                    let owned = key_buf.clone();
                    if metered {
                        let kb: usize = owned.iter().map(crate::budget::value_bytes).sum();
                        pending_bytes += crate::budget::GROUP_BYTES + kb * 2 + aggs.len() * 64;
                        if pending_bytes >= 64 * 1024 {
                            agg_guard.reserve(pending_bytes)?;
                            pending_bytes = 0;
                        }
                    }
                    group_map.insert(owned.clone(), id);
                    groups.push((owned, states));
                    id
                }
            };
            let states = &mut groups[gid].1;
            for (state, (_, arg)) in states.iter_mut().zip(aggs.iter()) {
                match arg {
                    None => state.push_star(),
                    Some(expr) => {
                        let v = eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_fts)?;
                        state.push(v)?;
                    }
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        agg_guard.reserve(pending_bytes)?;
    }

    if groups.is_empty() && effective_group_by.is_empty() {
        let states = aggs.iter().map(|(f, _)| ExprAggState::new(*f)).collect();
        groups.push((Vec::new(), states));
    }

    let mut agg_cols: Vec<(String, DataType)> =
        Vec::with_capacity(effective_group_by.len() + aggs.len());
    for (gi, g) in effective_group_by.iter().enumerate() {
        if let SqlExpr::Column(c) = g
            && let Ok(idx) = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)
        {
            agg_cols.push(plan.needed_meta[idx].clone());
        } else {
            agg_cols.push((format!("group_{gi}"), DataType::Int64));
        }
    }
    for (i, (func, _)) in aggs.iter().enumerate() {
        agg_cols.push((format!("agg_{i}"), default_agg_type(*func)));
    }

    let mut agg_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (mut key, states) in groups {
        for state in states {
            key.push(state.finish());
        }
        agg_rows.push(key);
    }
    for (ci, (_, dt)) in agg_cols.iter_mut().enumerate() {
        if let Some(found) = agg_rows.iter().find_map(|r| value_data_type(&r[ci])) {
            *dt = found;
        }
    }

    finish_agg_rows(select, &aggs, &agg_cols, &agg_rows, &effective_group_by)
}
