//! Single-table JSON subcolumn projection and filter pushdown into `Reader::table_columns_json`
//! (ADR-0049).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use rizzdb_core::{
    Batch, Column, ColumnId, DataType, JsonPathFilter, JsonPathProj, Result, RowId, TableDef,
    TableId, TextFilter, Value, ValueRange, json_extract_typed,
};
use rizzdb_txn::JsonBitmapPred;

use crate::cost::{BitmapCostInput, choose_bitmap_vs_scan};
use crate::reader::Reader;
use crate::{AggFunc, CmpOp, Scan, optimize, plan_logical};

use super::binder;
use super::expr_eval::split_pushable_filter;
use super::parser::{ColRef, OrderTarget, SelectItem, SelectStmt, SqlExpr};

/// Plan for executing a single-table query via `Reader::table_columns_json` (shredded subcolumns)
/// or `JsonBitmapScan` (selective dynamic JSON path bitmap candidates).
pub(super) struct JsonSubcolPlan {
    pub(super) table_id: TableId,
    pub(super) def: TableDef,
    pub(super) qualifier: String,
    pub(super) needed_cols: Vec<ColumnId>,
    pub(super) needed_meta: Vec<(String, DataType)>,
    pub(super) needed_quals: Vec<String>,
    pub(super) range_filters: Vec<ValueRange>,
    pub(super) text_filters: Vec<TextFilter>,
    pub(super) json_filters: Vec<JsonPathFilter>,
    pub(super) json_projs: Vec<JsonPathProj>,
    pub(super) post_filter: Option<SqlExpr>,
    /// When selective, the `(index_name, exact_candidates)` chosen from a live `JsonBitmap` index.
    pub(super) json_bitmap: Option<(String, Vec<RowId>)>,
}

impl JsonSubcolPlan {
    /// If `expr` is a literal-path JSON extractor matching one of `self.json_projs`, returns its
    /// column index inside each emitted `Batch` (`self.needed_cols.len() + proj_idx`).
    pub(super) fn match_json_proj_col(&self, expr: &SqlExpr) -> Option<usize> {
        let (col_id, path, target) = parse_json_extract_call(expr, &self.def, &self.qualifier)?;
        let pos = self
            .json_projs
            .iter()
            .position(|jp| jp.column == col_id && jp.path == path && jp.target_type == target)?;
        Some(self.needed_cols.len() + pos)
    }

    /// Formats a concise plan summary for `EXPLAIN ANALYZE`.
    pub(super) fn plan_line(&self) -> String {
        if let Some((idx_name, cands)) = &self.json_bitmap {
            return format!("JsonBitmapScan {} (candidates={})", idx_name, cands.len());
        }
        let mut parts = vec![format!("TableColumnsScan {}", self.def.name)];
        if !self.json_filters.is_empty() {
            let fs: Vec<String> = self
                .json_filters
                .iter()
                .map(|f| {
                    format!(
                        "{}.{}:{:?}",
                        self.def.columns[f.column.index()].name,
                        f.path,
                        f.target_type
                    )
                })
                .collect();
            parts.push(format!("json_filters=[{}]", fs.join(", ")));
        }
        if !self.json_projs.is_empty() {
            let ps: Vec<String> = self
                .json_projs
                .iter()
                .map(|p| {
                    format!(
                        "{}.{}:{:?}",
                        self.def.columns[p.column.index()].name,
                        p.path,
                        p.target_type
                    )
                })
                .collect();
            parts.push(format!("json_projs=[{}]", ps.join(", ")));
        }
        parts.join(" ")
    }

    /// Opens the batch stream for this plan: either fetching exact `JsonBitmapScan` candidates
    /// or streaming shredded subcolumns via `Reader::table_columns_json`.
    pub(super) fn open_batches<'r>(
        &'r self,
        reader: &'r impl Reader,
    ) -> Result<Box<dyn Iterator<Item = Result<Batch>> + 'r>> {
        if let Some((_, cands)) = &self.json_bitmap {
            if cands.is_empty() {
                return Ok(Box::new(std::iter::empty()));
            }
            let mut fetch_set: BTreeSet<ColumnId> = self.needed_cols.iter().copied().collect();
            for rf in &self.range_filters {
                fetch_set.insert(rf.column);
            }
            for tf in &self.text_filters {
                fetch_set.insert(tf.column);
            }
            for jf in &self.json_filters {
                fetch_set.insert(jf.column);
            }
            for jp in &self.json_projs {
                fetch_set.insert(jp.column);
            }
            let fetch_cols: Vec<ColumnId> = fetch_set.into_iter().collect();
            let fetched = reader.fetch_rows_columns(self.table_id, cands, &fetch_cols)?;
            crate::budget::charge_batch(&fetched);
            crate::budget::check()?;

            let pos_of = |c: ColumnId| {
                fetch_cols
                    .binary_search(&c)
                    .expect("column included in fetch_cols")
            };
            let mut keep: Vec<usize> = Vec::with_capacity(fetched.len());
            'row: for r in 0..fetched.len() {
                for rf in &self.range_filters {
                    let v = fetched.columns[pos_of(rf.column)].get(r);
                    if !value_matches_range(&v, &rf.lower, &rf.upper) {
                        continue 'row;
                    }
                }
                for tf in &self.text_filters {
                    let v = fetched.columns[pos_of(tf.column)].get(r);
                    if !tf.matches(&v) {
                        continue 'row;
                    }
                }
                for jf in &self.json_filters {
                    let v = fetched.columns[pos_of(jf.column)].get(r);
                    let Value::Json(j) = v else {
                        continue 'row;
                    };
                    let Ok(ev) = json_extract_typed(&j, &jf.path, jf.target_type) else {
                        continue 'row;
                    };
                    if ev == Value::Null
                        || !value_matches_range(&ev, &jf.range.lower, &jf.range.upper)
                    {
                        continue 'row;
                    }
                }
                keep.push(r);
            }
            if keep.is_empty() {
                return Ok(Box::new(std::iter::empty()));
            }
            let out_ids: Vec<RowId> = keep.iter().map(|&r| fetched.row_ids[r]).collect();
            let mut out_cols: Vec<Column> =
                Vec::with_capacity(self.needed_cols.len() + self.json_projs.len());
            for &c in &self.needed_cols {
                out_cols.push(fetched.columns[pos_of(c)].gather(&keep));
            }
            for jp in &self.json_projs {
                let src = &fetched.columns[pos_of(jp.column)];
                let mut col = Column::with_capacity(jp.target_type, keep.len());
                for &r in &keep {
                    let val = match src.get(r) {
                        Value::Json(j) => {
                            json_extract_typed(&j, &jp.path, jp.target_type).unwrap_or(Value::Null)
                        }
                        _ => Value::Null,
                    };
                    col.push(&val);
                }
                out_cols.push(col);
            }
            return Ok(Box::new(std::iter::once(Ok(Batch {
                row_ids: out_ids,
                columns: out_cols,
            }))));
        }

        reader.table_columns_json(
            self.table_id,
            &self.needed_cols,
            &self.range_filters,
            &self.text_filters,
            &self.json_filters,
            &self.json_projs,
        )
    }
}

fn value_matches_range(val: &Value, lower: &Bound<Value>, upper: &Bound<Value>) -> bool {
    if *val == Value::Null {
        return false;
    }
    let lo_ok = match lower {
        Bound::Unbounded => true,
        Bound::Included(l) => val >= l,
        Bound::Excluded(l) => val > l,
    };
    if !lo_ok {
        return false;
    }
    match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => val <= u,
        Bound::Excluded(u) => val < u,
    }
}

fn json_func_target_type(name: &str) -> Option<DataType> {
    match name {
        "JSON_TEXT" => Some(DataType::Text),
        "JSON_INT" => Some(DataType::Int64),
        "JSON_FLOAT" => Some(DataType::Float64),
        "JSON_BOOL" => Some(DataType::Bool),
        "JSON_EXTRACT" => Some(DataType::Json),
        _ => None,
    }
}

fn resolve_table_col(c: &ColRef, def: &TableDef, qualifier: &str) -> Option<ColumnId> {
    if let Some(t) = &c.table
        && !t.eq_ignore_ascii_case(qualifier)
        && !t.eq_ignore_ascii_case(&def.name)
    {
        return None;
    }
    def.live_columns()
        .find(|(_, col)| col.name.eq_ignore_ascii_case(&c.column))
        .map(|(id, _)| id)
}

fn parse_json_extract_call(
    expr: &SqlExpr,
    def: &TableDef,
    qualifier: &str,
) -> Option<(ColumnId, String, DataType)> {
    let SqlExpr::Func { name, args } = expr else {
        return None;
    };
    let target = json_func_target_type(name)?;
    if args.len() != 2 {
        return None;
    }
    let SqlExpr::Column(c) = &args[0] else {
        return None;
    };
    let SqlExpr::Literal(Value::Text(raw_path)) = &args[1] else {
        return None;
    };
    let cid = resolve_table_col(c, def, qualifier)?;
    if def.columns[cid.index()].data_type != DataType::Json {
        return None;
    }
    let norm = raw_path.strip_prefix("$.").unwrap_or(raw_path);
    if norm.is_empty() {
        return None;
    }
    Some((cid, norm.to_owned(), target))
}

fn cmp_to_range(col: ColumnId, op: CmpOp, val: Value) -> Option<ValueRange> {
    let (lower, upper) = match op {
        CmpOp::Eq => (Bound::Included(val.clone()), Bound::Included(val)),
        CmpOp::Ge => (Bound::Included(val), Bound::Unbounded),
        CmpOp::Gt => (Bound::Excluded(val), Bound::Unbounded),
        CmpOp::Le => (Bound::Unbounded, Bound::Included(val)),
        CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(val)),
        CmpOp::Ne => return None,
    };
    Some(ValueRange {
        column: col,
        lower,
        upper,
    })
}

fn flip_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

fn flatten_and<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    match expr {
        SqlExpr::And(a, b) => {
            flatten_and(a, out);
            flatten_and(b, out);
        }
        other => out.push(other),
    }
}

fn try_extract_filter(
    conj: &SqlExpr,
    def: &TableDef,
    qualifier: &str,
    range_filters: &mut Vec<ValueRange>,
    text_filters: &mut Vec<TextFilter>,
    json_filters: &mut Vec<JsonPathFilter>,
) -> bool {
    match conj {
        SqlExpr::Cmp(op, a, b) => {
            // Plain column op literal (or literal op column).
            let plain = match (a.as_ref(), b.as_ref()) {
                (SqlExpr::Column(c), SqlExpr::Literal(v)) => Some((c, *op, v)),
                (SqlExpr::Literal(v), SqlExpr::Column(c)) => Some((c, flip_cmp(*op), v)),
                _ => None,
            };
            if let Some((c, op, v)) = plain
                && *v != Value::Null
                && let Some(cid) = resolve_table_col(c, def, qualifier)
                && def.columns[cid.index()].data_type.admits(v)
                && let Some(vr) = cmp_to_range(cid, op, v.clone())
            {
                range_filters.push(vr);
                return true;
            }
            // Typed JSON extractor op literal (or literal op JSON extractor).
            let json_side = match (a.as_ref(), b.as_ref()) {
                (lhs, SqlExpr::Literal(v)) => {
                    parse_json_extract_call(lhs, def, qualifier).map(|j| (j, *op, v))
                }
                (SqlExpr::Literal(v), rhs) => {
                    parse_json_extract_call(rhs, def, qualifier).map(|j| (j, flip_cmp(*op), v))
                }
                _ => None,
            };
            if let Some(((cid, path, target), op, v)) = json_side
                && target != DataType::Json
                && *v != Value::Null
                && target.admits(v)
                && let Some(vr) = cmp_to_range(cid, op, v.clone())
            {
                json_filters.push(JsonPathFilter {
                    column: cid,
                    path,
                    target_type: target,
                    range: vr,
                });
                return true;
            }
            false
        }
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            if let (SqlExpr::Column(c), SqlExpr::Literal(Value::Text(pat))) =
                (expr.as_ref(), pattern.as_ref())
                && let Some(cid) = resolve_table_col(c, def, qualifier)
                && def.columns[cid.index()].data_type == DataType::Text
            {
                text_filters.push(TextFilter::like(cid, pat, *negated));
                return true;
            }
            false
        }
        _ => false,
    }
}

fn collect_refs(
    expr: &SqlExpr,
    def: &TableDef,
    qualifier: &str,
    needed_cols: &mut Vec<ColumnId>,
    json_projs: &mut Vec<JsonPathProj>,
) {
    if let Some((cid, path, target)) = parse_json_extract_call(expr, def, qualifier) {
        if !json_projs
            .iter()
            .any(|p| p.column == cid && p.path == path && p.target_type == target)
        {
            json_projs.push(JsonPathProj {
                column: cid,
                path,
                target_type: target,
            });
        }
        return;
    }
    match expr {
        SqlExpr::Column(c) => {
            if let Some(cid) = resolve_table_col(c, def, qualifier)
                && !needed_cols.contains(&cid)
            {
                needed_cols.push(cid);
            }
        }
        SqlExpr::Literal(_) | SqlExpr::Param(_) => {}
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_refs(a, def, qualifier, needed_cols, json_projs);
            }
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_refs(a, def, qualifier, needed_cols, json_projs);
            collect_refs(b, def, qualifier, needed_cols, json_projs);
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) | SqlExpr::Cast { expr: a, .. } => {
            collect_refs(a, def, qualifier, needed_cols, json_projs);
        }
        SqlExpr::Like { expr, pattern, .. } => {
            collect_refs(expr, def, qualifier, needed_cols, json_projs);
            collect_refs(pattern, def, qualifier, needed_cols, json_projs);
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_refs(op, def, qualifier, needed_cols, json_projs);
            }
            for (w, t) in branches {
                collect_refs(w, def, qualifier, needed_cols, json_projs);
                collect_refs(t, def, qualifier, needed_cols, json_projs);
            }
            if let Some(el) = else_expr {
                collect_refs(el, def, qualifier, needed_cols, json_projs);
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_refs(a, def, qualifier, needed_cols, json_projs);
            }
        }
        SqlExpr::InSubquery { .. } | SqlExpr::Exists { .. } | SqlExpr::ScalarSubquery(_) => {}
    }
}

/// Attempts to build a [`JsonSubcolPlan`] for a single-table query using JSON path extractors.
///
/// Returns `None` when:
/// - the query has joins, no `FROM` table, or a derived subquery;
/// - the table has no `DataType::Json` column or the query has no pushable JSON path filters or
///   subcolumn projections; or
/// - an index scan (`OrderedIndex`, `Bitmap`, `PrimaryKey`) would be chosen for the plain
///   pushable `WHERE` conjuncts (preserving index selectivity).
pub(super) fn try_plan_json_subcol_scan(
    reader: &impl Reader,
    select: &SelectStmt,
    aggs: &[(AggFunc, Option<SqlExpr>)],
    effective_group_by: &[SqlExpr],
) -> Option<JsonSubcolPlan> {
    if !select.joins.is_empty() {
        return None;
    }
    let from = select.from.as_ref()?;
    if from.subquery.is_some() {
        return None;
    }
    let tid = reader.table_id(&from.name).ok()?;
    let def = reader.table_def(tid).ok()?;
    if !def
        .live_columns()
        .any(|(_, c)| c.data_type == DataType::Json)
    {
        return None;
    }
    let qualifier = from.alias.as_deref().unwrap_or(&from.name).to_owned();

    // Respect index plans when plain pushable WHERE conjuncts can use an index.
    let (pushable_filter, _) = split_pushable_filter(select.filter.as_ref());
    if pushable_filter.is_some() {
        let probe = SelectStmt {
            ctes: Vec::new(),
            distinct: false,
            items: vec![SelectItem::Wildcard],
            from: select.from.clone(),
            joins: Vec::new(),
            filter: pushable_filter,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
        };
        if let Ok(logical) = binder::bind_select(reader, &probe) {
            let opt = optimize(logical);
            if let Ok(physical) = plan_logical(reader, &opt) {
                let defer_to_index = if aggs.is_empty() && effective_group_by.is_empty() {
                    !matches!(physical.scan, Scan::TableColumns { .. })
                } else {
                    matches!(
                        physical.scan,
                        Scan::RowPoint { .. } | Scan::RowPoints { .. }
                    )
                };
                if defer_to_index {
                    return None;
                }
            }
        }
    }

    let mut range_filters = Vec::new();
    let mut text_filters = Vec::new();
    let mut json_filters = Vec::new();
    let mut leftover = Vec::new();
    if let Some(f) = &select.filter {
        let mut conjs = Vec::new();
        flatten_and(f, &mut conjs);
        for c in conjs {
            if !try_extract_filter(
                c,
                &def,
                &qualifier,
                &mut range_filters,
                &mut text_filters,
                &mut json_filters,
            ) {
                leftover.push(c.clone());
            }
        }
    }
    let post_filter = leftover
        .into_iter()
        .reduce(|a, b| SqlExpr::And(Box::new(a), Box::new(b)));

    let mut needed_cols: Vec<ColumnId> = Vec::new();
    let mut json_projs: Vec<JsonPathProj> = Vec::new();
    if select
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::Wildcard))
    {
        for (id, _) in def.live_columns() {
            needed_cols.push(id);
        }
    }
    if aggs.is_empty() && effective_group_by.is_empty() {
        for item in &select.items {
            match item {
                SelectItem::Wildcard => {}
                SelectItem::Column { col, .. } => {
                    if let Some(cid) = resolve_table_col(col, &def, &qualifier)
                        && !needed_cols.contains(&cid)
                    {
                        needed_cols.push(cid);
                    }
                }
                SelectItem::Agg { col: Some(c), .. } => {
                    if let Some(cid) = resolve_table_col(c, &def, &qualifier)
                        && !needed_cols.contains(&cid)
                    {
                        needed_cols.push(cid);
                    }
                }
                SelectItem::Agg { col: None, .. } => {}
                SelectItem::Expr { expr, .. } => {
                    collect_refs(expr, &def, &qualifier, &mut needed_cols, &mut json_projs);
                }
            }
        }
        for o in &select.order_by {
            match &o.target {
                OrderTarget::Col(c) => {
                    if let Some(cid) = resolve_table_col(c, &def, &qualifier)
                        && !needed_cols.contains(&cid)
                    {
                        needed_cols.push(cid);
                    }
                }
                OrderTarget::Expr(e) => {
                    collect_refs(e, &def, &qualifier, &mut needed_cols, &mut json_projs);
                }
                OrderTarget::Agg { .. } | OrderTarget::Ordinal(_) => {}
            }
        }
    } else {
        for g in effective_group_by {
            collect_refs(g, &def, &qualifier, &mut needed_cols, &mut json_projs);
        }
        for (_, arg) in aggs {
            if let Some(e) = arg {
                collect_refs(e, &def, &qualifier, &mut needed_cols, &mut json_projs);
            }
        }
    }
    if let Some(pf) = &post_filter {
        collect_refs(pf, &def, &qualifier, &mut needed_cols, &mut json_projs);
    }

    if json_filters.is_empty() && json_projs.is_empty() {
        return None;
    }

    // Check whether a live `IndexKind::JsonBitmap` index can answer `json_filters` selectively.
    let json_bitmap = if !json_filters.is_empty() {
        let indexes = reader.indexes_of(tid);
        let mut by_col: BTreeMap<ColumnId, Vec<&JsonPathFilter>> = BTreeMap::new();
        for jf in &json_filters {
            by_col.entry(jf.column).or_default().push(jf);
        }
        let mut chosen_name: Option<String> = None;
        let mut combined: Option<rizzdb_txn::Candidates> = None;
        for (col, jfs) in &by_col {
            let Some(idx) = indexes
                .iter()
                .filter(|i| i.json_bitmap_column() == Some(*col))
                .min_by_key(|i| i.id)
            else {
                continue;
            };
            let preds: Vec<JsonBitmapPred<'_>> = jfs
                .iter()
                .map(|jf| JsonBitmapPred::Range {
                    path: &jf.path,
                    target_type: jf.target_type,
                    range: &jf.range,
                })
                .collect();
            if let Ok(set) = reader.json_bitmap_eval(idx.id, &preds) {
                if chosen_name.is_none() {
                    chosen_name = Some(idx.name.clone());
                }
                combined = Some(match combined {
                    Some(prev) => prev.and(&set),
                    None => set,
                });
            }
        }
        if let (Some(idx_name), Some(cands)) = (chosen_name, combined) {
            let total_rows = reader
                .table_rows_estimate(tid)
                .unwrap_or_else(|| cands.len().saturating_mul(4));
            let cand_len = cands.len();
            let fetch_cols = needed_cols.len().max(1) + 1;
            let selective = cand_len == 0
                || choose_bitmap_vs_scan(BitmapCostInput {
                    storage: def.storage,
                    rows: total_rows,
                    candidates: cand_len,
                    scan_cols: fetch_cols,
                    fetch_cols,
                    filter_conjuncts: range_filters.len() + text_filters.len() + json_filters.len(),
                    residual_conjuncts: range_filters.len() + text_filters.len(),
                    is_facet_fetch: false,
                });
            if selective {
                let ids: Vec<RowId> = cands.iter().map(RowId::new).collect();
                Some((idx_name, ids))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let needed_meta: Vec<(String, DataType)> = needed_cols
        .iter()
        .map(|cid| {
            let col = &def.columns[cid.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();
    let needed_quals = vec![qualifier.clone(); needed_cols.len()];

    Some(JsonSubcolPlan {
        table_id: tid,
        def,
        qualifier,
        needed_cols,
        needed_meta,
        needed_quals,
        range_filters,
        text_filters,
        json_filters,
        json_projs,
        post_filter,
        json_bitmap,
    })
}
