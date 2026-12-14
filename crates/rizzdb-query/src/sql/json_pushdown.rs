//! Single-table JSON subcolumn projection and filter pushdown into `Reader::table_columns_json`
//! (ADR-0049).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use rizzdb_core::{
    Batch, Column, ColumnId, DataType, IndexDef, JsonPathFilter, JsonPathProj, KeyRange, Result,
    RowId, TableDef, TableId, TextFilter, Value, ValueRange, json_extract_normalized_typed,
};
use rizzdb_txn::{Candidates, JsonBitmapPred};

use crate::cost::{BitmapCostInput, choose_bitmap_vs_scan};
use crate::reader::Reader;
use crate::{AggFunc, CmpOp, Order, Scan, optimize, plan_logical};

use super::binder;
use super::expr_eval::{select_item_name, split_pushable_filter};
use super::parser::{ColRef, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlExpr};

/// Pre-ordered Top-N selection produced by walking a readable ordered index (or PK) intersected
/// with a live `JsonBitmap` index.
pub(super) struct OrderedTopNPlan {
    pub(super) ordered_name: String,
    pub(super) json_name: String,
    pub(super) page_ids: Vec<RowId>,
    /// Columns already present in `covered_tuples` (empty for PK walks or empty results).
    pub(super) covered_cols: Vec<ColumnId>,
    /// Decoded index tuples aligned 1-to-1 with `page_ids` and `covered_cols`.
    pub(super) covered_tuples: Vec<Vec<Value>>,
    pub(super) limit: usize,
    pub(super) offset: usize,
}

/// Plan for executing a single-table query via `Reader::table_columns_json` (shredded subcolumns),
/// `JsonBitmapScan` (selective dynamic JSON path bitmap candidates), or `JsonOrderedTopNScan`
/// (ordered-index walk intersected with a `JsonBitmap` under `ORDER BY ... LIMIT`).
pub(crate) struct JsonSubcolPlan {
    pub(super) table_id: TableId,
    pub(crate) def: std::sync::Arc<TableDef>,
    pub(super) qualifier: String,
    pub(crate) needed_cols: Vec<ColumnId>,
    pub(super) range_filters: Vec<ValueRange>,
    pub(super) text_filters: Vec<TextFilter>,
    pub(super) json_filters: Vec<JsonPathFilter>,
    pub(crate) json_projs: Vec<JsonPathProj>,
    pub(super) post_filter: Option<SqlExpr>,
    /// When selective, the `(index_name, exact_candidates)` chosen from a live `JsonBitmap` index.
    pub(super) json_bitmap: Option<(String, Vec<RowId>)>,
    /// Budget reservation covering `json_bitmap` `Vec<RowId>`, refunded automatically on drop.
    pub(super) _json_bitmap_guard: crate::budget::BudgetGuard,
    /// JSON columns whose `json_filters` were answered exactly by `json_bitmap_eval`.
    pub(super) json_bitmap_covered_cols: BTreeSet<ColumnId>,
    /// When `Some`, an ordered index (or PK) walk intersected with `JsonBitmap` candidates already
    /// produced the exact ordered `[offset..offset+limit]` rows (plus any index-covered columns).
    pub(super) ordered_top_n: Option<OrderedTopNPlan>,
}

impl JsonSubcolPlan {
    /// The position in `json_projs` of the literal-path JSON extractor `expr`.
    pub(super) fn json_proj_of(&self, expr: &SqlExpr) -> Option<usize> {
        let (col_id, path, target) = parse_json_extract_call(expr, &self.def, &self.qualifier)?;
        self.json_projs
            .iter()
            .position(|jp| jp.column == col_id && jp.path == path && jp.target_type == target)
    }

    /// The rows of the ordered top-N page, laid out as `needed_cols` then `json_projs`; the
    /// index walk's covered columns come from its tuples, the rest is fetched.
    fn top_n_batch(&self, reader: &impl Reader, top_n: &OrderedTopNPlan) -> Result<Batch> {
        let has_tuples = top_n.covered_tuples.len() == top_n.page_ids.len();
        let covered = |c: &ColumnId| has_tuples && top_n.covered_cols.contains(c);
        let mut fetch_set: BTreeSet<ColumnId> = self
            .needed_cols
            .iter()
            .filter(|c| !covered(c))
            .copied()
            .collect();
        fetch_set.extend(self.json_projs.iter().map(|jp| jp.column));
        let fetch_cols: Vec<ColumnId> = fetch_set.into_iter().collect();
        let mut sorted_ids = top_n.page_ids.clone();
        sorted_ids.sort_unstable();
        sorted_ids.dedup();
        crate::budget::check_cancel()?;
        // whole-read: the ids of one top-N page (at most LIMIT + OFFSET).
        let fetched = reader.fetch_rows_columns(self.table_id, &sorted_ids, &fetch_cols)?;
        crate::budget::charge_batch(&fetched);
        crate::budget::check()?;
        let fetched_at: std::collections::HashMap<RowId, usize> = fetched
            .row_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i))
            .collect();
        let rows: Vec<(usize, usize)> = top_n
            .page_ids
            .iter()
            .enumerate()
            .filter_map(|(pos, id)| fetched_at.get(id).map(|&ri| (pos, ri)))
            .collect();
        let fetched_col = |c: ColumnId| {
            let at = fetch_cols.binary_search(&c).expect("fetched column");
            &fetched.columns[at]
        };
        let mut columns = Vec::with_capacity(self.needed_cols.len() + self.json_projs.len());
        for c in &self.needed_cols {
            let dt = self.def.columns[c.index()].data_type;
            let mut col = Column::with_capacity(dt, rows.len());
            match top_n.covered_cols.iter().position(|cc| cc == c) {
                Some(tp) if has_tuples => {
                    for &(pos, _) in &rows {
                        col.push(&top_n.covered_tuples[pos][tp]);
                    }
                }
                _ => {
                    let src = fetched_col(*c);
                    for &(_, ri) in &rows {
                        col.push(&src.get(ri));
                    }
                }
            }
            columns.push(col);
        }
        for jp in &self.json_projs {
            let src = fetched_col(jp.column);
            let mut col = Column::with_capacity(jp.target_type, rows.len());
            for &(_, ri) in &rows {
                let val = match src.get(ri) {
                    Value::Json(j) => json_extract_normalized_typed(&j, &jp.path, jp.target_type)
                        .unwrap_or(Value::Null),
                    _ => Value::Null,
                };
                col.push(&val);
            }
            columns.push(col);
        }
        Ok(Batch {
            row_ids: rows.iter().map(|&(pos, _)| top_n.page_ids[pos]).collect(),
            columns,
        })
    }

    /// Formats a concise plan summary for `EXPLAIN ANALYZE`.
    pub(super) fn plan_line(&self) -> String {
        if let Some(top_n) = &self.ordered_top_n {
            return format!(
                "JsonOrderedTopNScan {} + {} (limit={}, offset={})",
                top_n.ordered_name, top_n.json_name, top_n.limit, top_n.offset
            );
        }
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

    /// Opens the batch stream for this plan: either lazily streaming `JsonBitmapScan` candidates
    /// in bounded chunks or streaming shredded subcolumns via `Reader::table_columns_json`.
    pub(super) fn open_batches<'r>(
        &'r self,
        reader: &'r impl Reader,
        limit_hint: Option<usize>,
    ) -> Result<Box<dyn Iterator<Item = Result<Batch>> + 'r>> {
        if let Some((_, cands)) = &self.json_bitmap {
            if cands.is_empty() || limit_hint == Some(0) {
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
                if !self.json_bitmap_covered_cols.contains(&jf.column) {
                    fetch_set.insert(jf.column);
                }
            }
            for jp in &self.json_projs {
                fetch_set.insert(jp.column);
            }
            let fetch_cols: Vec<ColumnId> = fetch_set.into_iter().collect();
            let initial_chunk = match limit_hint {
                Some(n) => n.saturating_mul(2).clamp(32, 4096),
                None => 4096,
            };
            return Ok(Box::new(JsonBitmapBatchIter {
                plan: self,
                reader,
                cands,
                fetch_cols,
                pos: 0,
                chunk_size: initial_chunk,
            }));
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

/// Lazy chunked batch iterator over `JsonBitmapScan` candidate `RowId`s.
struct JsonBitmapBatchIter<'r, R: Reader> {
    plan: &'r JsonSubcolPlan,
    reader: &'r R,
    cands: &'r [RowId],
    fetch_cols: Vec<ColumnId>,
    pos: usize,
    chunk_size: usize,
}

impl<R: Reader> Iterator for JsonBitmapBatchIter<'_, R> {
    type Item = Result<Batch>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos < self.cands.len() {
            let end = self
                .pos
                .saturating_add(self.chunk_size)
                .min(self.cands.len());
            let slice = &self.cands[self.pos..end];
            self.pos = end;
            self.chunk_size = self.chunk_size.saturating_mul(2).min(4096);

            // Fast path when no columns need to be read at all (e.g. `COUNT(*)` over exact
            // bitmap candidates with no residual scalar filters).
            if self.fetch_cols.is_empty()
                && self.plan.needed_cols.is_empty()
                && self.plan.json_projs.is_empty()
                && self.plan.range_filters.is_empty()
                && self.plan.text_filters.is_empty()
                && self
                    .plan
                    .json_filters
                    .iter()
                    .all(|jf| self.plan.json_bitmap_covered_cols.contains(&jf.column))
            {
                return Some(Ok(Batch {
                    row_ids: slice.to_vec(),
                    columns: Vec::new(),
                }));
            }

            let fetched = match self
                .reader
                // whole-read: a slice of at most 4,096 candidate ids.
                .fetch_rows_columns(self.plan.table_id, slice, &self.fetch_cols)
            {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            crate::budget::charge_batch(&fetched);
            if let Err(e) = crate::budget::check() {
                return Some(Err(e));
            }

            let pos_of = |c: ColumnId| {
                self.fetch_cols
                    .binary_search(&c)
                    .expect("column included in fetch_cols")
            };
            let mut keep: Vec<usize> = Vec::with_capacity(fetched.len());
            'row: for r in 0..fetched.len() {
                for rf in &self.plan.range_filters {
                    let v = fetched.columns[pos_of(rf.column)].get(r);
                    if !value_matches_range(&v, &rf.lower, &rf.upper) {
                        continue 'row;
                    }
                }
                for tf in &self.plan.text_filters {
                    let v = fetched.columns[pos_of(tf.column)].get(r);
                    match tf.try_matches(&v) {
                        Ok(true) => {}
                        Ok(false) => continue 'row,
                        Err(e) => return Some(Err(e)),
                    }
                }
                for jf in &self.plan.json_filters {
                    if self.plan.json_bitmap_covered_cols.contains(&jf.column) {
                        continue;
                    }
                    let v = fetched.columns[pos_of(jf.column)].get(r);
                    let Value::Json(j) = v else {
                        continue 'row;
                    };
                    let Ok(ev) = json_extract_normalized_typed(&j, &jf.path, jf.target_type) else {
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
                continue;
            }
            let out_ids: Vec<RowId> = keep.iter().map(|&r| fetched.row_ids[r]).collect();
            let mut out_cols: Vec<Column> =
                Vec::with_capacity(self.plan.needed_cols.len() + self.plan.json_projs.len());
            for &c in &self.plan.needed_cols {
                out_cols.push(fetched.columns[pos_of(c)].gather(&keep));
            }
            for jp in &self.plan.json_projs {
                let src = &fetched.columns[pos_of(jp.column)];
                let mut col = Column::with_capacity(jp.target_type, keep.len());
                for &r in &keep {
                    let val = match src.get(r) {
                        Value::Json(j) => {
                            json_extract_normalized_typed(&j, &jp.path, jp.target_type)
                                .unwrap_or(Value::Null)
                        }
                        _ => Value::Null,
                    };
                    col.push(&val);
                }
                out_cols.push(col);
            }
            return Some(Ok(Batch {
                row_ids: out_ids,
                columns: out_cols,
            }));
        }
        None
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
        && t != qualifier
    {
        return None;
    }
    def.live_column_named(&c.column)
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
                && (op == CmpOp::Eq || def.columns[cid.index()].data_type.is_orderable())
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
        SqlExpr::InSet { expr, .. } => {
            collect_refs(expr, def, qualifier, needed_cols, json_projs);
        }
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
    }
}

/// Physical-optimizer entrypoint for non-aggregate JSON bitmap / subcolumn scans.
pub(crate) fn plan_json_subcol_scan(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Option<JsonSubcolPlan>> {
    Ok(try_plan_json_subcol_scan(reader, select, &[], &[]))
}

/// Physical-optimizer entrypoint for aggregate JSON bitmap / subcolumn scans.
pub(crate) fn plan_json_subcol_agg(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Option<JsonSubcolPlan>> {
    if !select.joins.is_empty() {
        return Ok(None);
    }
    let Some(from) = &select.from else {
        return Ok(None);
    };
    if from.subquery.is_some() {
        return Ok(None);
    }
    let Ok(tid) = reader.table_id(&from.name) else {
        return Ok(None);
    };
    let Ok(def) = reader.table_def(tid) else {
        return Ok(None);
    };
    let aggs = super::expr_eval::agg::collect_select_aggs(select)?;
    let std_aggs: Option<Vec<(AggFunc, Option<SqlExpr>)>> = aggs
        .iter()
        .map(|s| match s {
            super::expr_eval::AggSpec::Std(f, a) => Some((*f, a.clone())),
            super::expr_eval::AggSpec::StringAgg { .. } => None,
        })
        .collect();
    let Some(std) = std_aggs else {
        return Ok(None);
    };
    let full_quals: Vec<String> = super::expr_eval::build_scan_schema(reader, select)?
        .into_iter()
        .map(|(q, _, _)| q)
        .collect();
    let full_meta: Vec<(String, DataType)> = def
        .live_columns()
        .map(|(_, c)| (c.name.clone(), c.data_type))
        .collect();
    let effective_group_by =
        super::expr_eval::expand_group_by_aliases(select, &full_meta, &full_quals);
    Ok(try_plan_json_subcol_scan(
        reader,
        select,
        &std,
        &effective_group_by,
    ))
}

/// Attempts to build a [`JsonSubcolPlan`] for a single-table query using JSON path extractors.
///
/// Returns `None` when:
/// - the query has joins, no `FROM` table, or a derived subquery;
/// - the table has no `DataType::Json` column or the query has no pushable JSON path filters or
///   subcolumn projections; or
/// - an index scan (`OrderedIndex`, `Bitmap`, `PrimaryKey`) would be chosen for the plain
///   pushable `WHERE` conjuncts (preserving index selectivity).
pub(crate) fn try_plan_json_subcol_scan(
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

    let is_non_agg = aggs.is_empty() && effective_group_by.is_empty();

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
        .any(|it| matches!(it, SelectItem::QualifiedWildcard(q) if q != &qualifier))
    {
        return None;
    }
    if select
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)))
    {
        for (id, _) in def.live_columns() {
            needed_cols.push(id);
        }
    }
    if is_non_agg {
        for item in &select.items {
            match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {}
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

    let eval_jbm = |indexes: &[IndexDef],
                    covered: &mut BTreeSet<ColumnId>|
     -> Option<(String, Candidates)> {
        let mut by_col: BTreeMap<ColumnId, Vec<&JsonPathFilter>> = BTreeMap::new();
        for jf in &json_filters {
            by_col.entry(jf.column).or_default().push(jf);
        }
        let mut chosen_name: Option<String> = None;
        let mut combined: Option<Candidates> = None;
        for (col, jfs) in &by_col {
            let Some(idx) = indexes
                .iter()
                .filter(|i| i.json_bitmap_column() == Some(*col))
                .min_by_key(|i| i.id)
            else {
                continue;
            };
            let raw_paths: Vec<String> = jfs.iter().map(|jf| format!("$.{}", jf.path)).collect();
            let preds: Vec<JsonBitmapPred<'_>> = jfs
                .iter()
                .zip(&raw_paths)
                .map(|(jf, rp)| JsonBitmapPred::Range {
                    path: rp.as_str(),
                    target_type: jf.target_type,
                    range: &jf.range,
                })
                .collect();
            if let Ok(set) = reader.json_bitmap_eval(idx.id, &preds) {
                if chosen_name.is_none() {
                    chosen_name = Some(idx.name.clone());
                }
                covered.insert(*col);
                combined = Some(match combined {
                    Some(prev) => prev.and(&set),
                    None => set,
                });
            }
        }
        match (chosen_name, combined) {
            (Some(idx_name), Some(cands)) => Some((idx_name, cands)),
            _ => None,
        }
    };

    let ordered_top_n_shape = is_non_agg
        && !select.distinct
        && !select.order_by.is_empty()
        && select.limit.is_some()
        && post_filter.is_none()
        && text_filters.is_empty()
        && !json_filters.is_empty();
    let has_pk_range = range_filters.iter().any(|rf| def.is_key_column(rf.column));

    let mut json_bitmap_covered_cols = BTreeSet::new();
    let mut indexes: Option<Vec<IndexDef>> = None;
    let mut jbm_eval: Option<(String, Candidates)> = None;

    // Fast path: when the query has `ORDER BY ... LIMIT` with JSON filters and no PK point lookup,
    // evaluate `JsonBitmap` and try walking an ordered index covering `range_filters + order_by`
    // up front, skipping the scalar planner probe & bitmap intersection completely.
    if ordered_top_n_shape && !has_pk_range {
        let idxs = reader.indexes_of(tid);
        jbm_eval = eval_jbm(&idxs, &mut json_bitmap_covered_cols);
        if let Some((ref idx_name, ref cands)) = jbm_eval
            && json_filters
                .iter()
                .all(|jf| json_bitmap_covered_cols.contains(&jf.column))
            && let Some(lim) = select.limit
            && let Some(top_n) = try_plan_ordered_json_top_n(
                reader,
                select,
                tid,
                &def,
                &qualifier,
                &idxs,
                &range_filters,
                false,
                cands,
                idx_name,
                lim,
                select.offset.unwrap_or(0),
            )
        {
            return Some(JsonSubcolPlan {
                table_id: tid,
                def,
                qualifier,
                needed_cols,
                range_filters,
                text_filters,
                json_filters,
                json_projs,
                post_filter,
                json_bitmap: None,
                _json_bitmap_guard: crate::budget::BudgetGuard::new(),
                json_bitmap_covered_cols,
                ordered_top_n: Some(top_n),
            });
        }
        indexes = Some(idxs);
    }

    // Respect index plans when plain pushable WHERE conjuncts can use an index. When the plain
    // filter selects a scalar `BitmapScan`, retain it so we can intersect it with any live
    // `JsonBitmap` index rather than discarding the JSON index.
    let (pushable_filter, _) = split_pushable_filter(select.filter.as_ref());
    let mut scalar_bitmap_scan: Option<rizzdb_txn::BitmapScan> = None;
    let mut scalar_bitmap_est: Option<u64> = None;
    let mut scalar_bitmap_exact = false;
    let mut plain_used_ordered_index = false;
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
            limit_expr: None,
            offset_expr: None,
            unions: Vec::new(),
        };
        if let Ok(logical) = binder::bind_select(&crate::reader::ReaderCatalog(reader), &probe) {
            let opt = optimize(logical);
            crate::budget::check_cancel().ok()?;
            if let Ok(physical) = plan_logical(reader, &opt) {
                match &physical.scan {
                    Scan::TableColumns { .. } => {}
                    Scan::Bitmap { estimate, .. } => {
                        scalar_bitmap_scan = physical.scan.bitmap_scan(tid);
                        scalar_bitmap_est = *estimate;
                        scalar_bitmap_exact = physical.residual.is_none();
                    }
                    Scan::OrderedIndex { .. } if is_non_agg => {
                        plain_used_ordered_index = true;
                    }
                    _ if is_non_agg => return None,
                    Scan::RowPoint { .. } | Scan::RowPoints { .. } => return None,
                    _ => {}
                }
            }
        }
    }

    if !json_filters.is_empty() && indexes.is_none() {
        let idxs = reader.indexes_of(tid);
        jbm_eval = eval_jbm(&idxs, &mut json_bitmap_covered_cols);
        indexes = Some(idxs);
    }

    let mut ordered_top_n: Option<OrderedTopNPlan> = None;
    let mut json_bitmap_guard = crate::budget::BudgetGuard::new();
    let json_bitmap = if let Some((idx_name, mut cands)) = jbm_eval {
        let mut scalar_intersected = false;
        if let Some(sbs) = scalar_bitmap_scan.as_ref() {
            let req = rizzdb_txn::FacetRequest {
                rows: None,
                rows_not: None,
                table: sbs.table,
                filters: sbs.conds.clone(),
                selections: Vec::new(),
                counts: Vec::new(),
            };
            if let Ok(Some(scalar_cands)) = reader.try_facet_matched_rows(&req) {
                cands = cands.and(&scalar_cands);
                scalar_intersected = true;
            }
        }

        if ordered_top_n_shape
            && scalar_intersected
            && scalar_bitmap_exact
            && json_filters
                .iter()
                .all(|jf| json_bitmap_covered_cols.contains(&jf.column))
            && let Some(lim) = select.limit
        {
            ordered_top_n = try_plan_ordered_json_top_n(
                reader,
                select,
                tid,
                &def,
                &qualifier,
                indexes.as_deref().unwrap_or(&[]),
                &range_filters,
                true,
                &cands,
                &idx_name,
                lim,
                select.offset.unwrap_or(0),
            );
        }

        if ordered_top_n.is_some() {
            None
        } else if plain_used_ordered_index {
            return None;
        } else {
            if is_non_agg
                && scalar_bitmap_scan.is_some()
                && !scalar_intersected
                && scalar_bitmap_est.is_some_and(|est| est < cands.len())
            {
                return None;
            }
            let total_rows = reader
                .table_rows_estimate(tid)
                .unwrap_or_else(|| cands.len().saturating_mul(4));
            let cand_len = cands.len();
            let unordered_limit = if is_non_agg && select.order_by.is_empty() && !select.distinct {
                select
                    .limit
                    .map(|l| select.offset.unwrap_or(0).saturating_add(l))
            } else {
                None
            };
            let fetch_cols = needed_cols.len().max(1) + usize::from(!json_projs.is_empty());
            let effective_cands = match unordered_limit {
                Some(stop)
                    if stop <= 4096
                        && post_filter.is_none()
                        && (scalar_intersected
                            || (range_filters.is_empty() && text_filters.is_empty())) =>
                {
                    cand_len.min((stop as u64).saturating_mul(2))
                }
                _ => cand_len,
            };
            let selective = cand_len == 0
                || scalar_intersected
                || choose_bitmap_vs_scan(BitmapCostInput {
                    storage: def.storage,
                    rows: total_rows,
                    candidates: effective_cands,
                    scan_cols: fetch_cols,
                    fetch_cols,
                    filter_conjuncts: range_filters.len() + text_filters.len() + json_filters.len(),
                    residual_conjuncts: range_filters.len() + text_filters.len(),
                    is_facet_fetch: false,
                });
            if selective {
                let cand_usize = usize::try_from(cand_len).unwrap_or(usize::MAX);
                let need_bytes = cand_usize.saturating_mul(std::mem::size_of::<RowId>());
                // Reserve atomically without latching `Meter::exceeded` so over-budget candidate
                // sets fall back cleanly to the streaming scan even under concurrent pool pressure.
                if crate::budget::metered()
                    && !matches!(json_bitmap_guard.try_reserve(need_bytes), Ok(true))
                {
                    json_bitmap_covered_cols.clear();
                    None
                } else {
                    let ids: Vec<RowId> = cands.iter().map(RowId::new).collect();
                    Some((idx_name, ids))
                }
            } else {
                json_bitmap_covered_cols.clear();
                None
            }
        }
    } else {
        if plain_used_ordered_index {
            return None;
        }
        json_bitmap_covered_cols.clear();
        None
    };

    // For non-aggregate queries whose plain filter selected a scalar `BitmapScan`, defer to that
    // scalar bitmap scan if neither `ordered_top_n` nor `json_bitmap` was chosen.
    if is_non_agg
        && scalar_bitmap_scan.is_some()
        && ordered_top_n.is_none()
        && json_bitmap.is_none()
    {
        return None;
    }

    Some(JsonSubcolPlan {
        table_id: tid,
        def,
        qualifier,
        needed_cols,
        range_filters,
        text_filters,
        json_filters,
        json_projs,
        post_filter,
        json_bitmap,
        _json_bitmap_guard: json_bitmap_guard,
        json_bitmap_covered_cols,
        ordered_top_n,
    })
}

/// Resolves `order_by` to plain non-nullable key-typed table columns for ordered-index walks.
fn resolve_plain_order_cols(
    order_by: &[OrderItem],
    select: &SelectStmt,
    def: &TableDef,
    qualifier: &str,
) -> Option<Vec<(ColumnId, Order)>> {
    let mut expanded: Vec<(String, Option<ColumnId>)> = Vec::new();
    for (i, item) in select.items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => {
                for (cid, col) in def.live_columns() {
                    expanded.push((col.name.clone(), Some(cid)));
                }
            }
            SelectItem::QualifiedWildcard(q) if q == qualifier => {
                for (cid, col) in def.live_columns() {
                    expanded.push((col.name.clone(), Some(cid)));
                }
            }
            SelectItem::QualifiedWildcard(_) => return None,
            SelectItem::Column { col, alias } => {
                let cid = resolve_table_col(col, def, qualifier)?;
                let name = alias.clone().unwrap_or_else(|| col.column.clone());
                expanded.push((name, Some(cid)));
            }
            SelectItem::Expr { expr, .. } => {
                let name = select_item_name(item, i);
                let cid = match expr {
                    SqlExpr::Column(c) => resolve_table_col(c, def, qualifier),
                    _ => None,
                };
                expanded.push((name, cid));
            }
            SelectItem::Agg { .. } => return None,
        }
        if rizzdb_sql::Limit::Columns.max() < expanded.len() {
            return None;
        }
    }

    let mut out = Vec::with_capacity(order_by.len());
    for item in order_by {
        let cid = match &item.target {
            OrderTarget::Col(col) => {
                if let Some(t) = &col.table {
                    if t != qualifier {
                        return None;
                    }
                    def.live_column_named(&col.column)?
                } else {
                    let matches: Vec<usize> = expanded
                        .iter()
                        .enumerate()
                        .filter(|(_, (n, _))| *n == col.column)
                        .map(|(i, _)| i)
                        .collect();
                    match matches.as_slice() {
                        [one] => expanded[*one].1?,
                        [] => def.live_column_named(&col.column)?,
                        _ => return None,
                    }
                }
            }
            OrderTarget::Ordinal(n) => expanded.get(n.checked_sub(1)?)?.1?,
            OrderTarget::Expr(SqlExpr::Column(c)) => {
                if let Some(t) = &c.table
                    && t != qualifier
                {
                    return None;
                }
                def.live_column_named(&c.column)?
            }
            _ => return None,
        };
        let col_def = &def.columns[cid.index()];
        if col_def.nullable
            || !col_def.data_type.is_key_type()
            || col_def.data_type == DataType::Float64
        {
            return None;
        }
        out.push((cid, item.order));
    }
    Some(out)
}

/// Walks a readable ordered index (or primary key) intersected with `cands` (exact `JsonBitmap`
/// matches) to collect the exact `[offset..offset+limit]` rows without touching rejected rows.
#[allow(clippy::too_many_arguments)]
fn try_plan_ordered_json_top_n(
    reader: &impl Reader,
    select: &SelectStmt,
    tid: TableId,
    def: &TableDef,
    qualifier: &str,
    indexes: &[IndexDef],
    range_filters: &[ValueRange],
    scalar_exact_in_cands: bool,
    cands: &Candidates,
    json_idx_name: &str,
    limit: usize,
    offset: usize,
) -> Option<OrderedTopNPlan> {
    const WALK_PAGE_MAX: usize = 4_096;

    let take_n = offset.saturating_add(limit);
    if take_n > WALK_PAGE_MAX {
        return None;
    }
    let order_cols = resolve_plain_order_cols(&select.order_by, select, def, qualifier)?;
    if limit == 0 || cands.is_empty() {
        return Some(OrderedTopNPlan {
            ordered_name: "empty".to_owned(),
            json_name: json_idx_name.to_owned(),
            page_ids: Vec::new(),
            covered_cols: Vec::new(),
            covered_tuples: Vec::new(),
            limit,
            offset,
        });
    }

    // Extract single-value equality filters from `range_filters`.
    let mut pinned_eq: BTreeMap<ColumnId, Value> = BTreeMap::new();
    let mut non_eq_cols: BTreeSet<ColumnId> = BTreeSet::new();
    for rf in range_filters {
        match (&rf.lower, &rf.upper) {
            (Bound::Included(lo), Bound::Included(hi))
                if lo == hi
                    && *lo != Value::Null
                    && def.columns[rf.column.index()].data_type != DataType::Float64 =>
            {
                if let Some(prev) = pinned_eq.get(&rf.column) {
                    if prev != lo {
                        // Contradictory equality conjuncts -> defer to normal path (returns 0 rows).
                        return None;
                    }
                } else {
                    pinned_eq.insert(rf.column, lo.clone());
                }
            }
            _ => {
                non_eq_cols.insert(rf.column);
            }
        }
    }

    let range_filters_covered_by = |prefix_cols: &[ColumnId]| -> bool {
        if scalar_exact_in_cands {
            return true;
        }
        range_filters.iter().all(|rf| {
            !non_eq_cols.contains(&rf.column)
                && pinned_eq.contains_key(&rf.column)
                && prefix_cols.contains(&rf.column)
        })
    };

    let table_rows = reader
        .table_rows_estimate(tid)
        .unwrap_or_else(|| cands.len().saturating_mul(4))
        .max(1);

    // 1. Search readable ordered secondary indexes matching `(eq_prefix, order_cols)`.
    let mut matches: Vec<(&IndexDef, bool, KeyRange, usize)> = Vec::new();
    for idx in indexes {
        if !idx.is_ordered() || !reader.index_readable(idx.id) {
            continue;
        }
        let cols = idx.ordered_columns();
        let mut eq = Vec::new();
        for &c in cols {
            if non_eq_cols.contains(&c) {
                break;
            }
            match pinned_eq.get(&c) {
                Some(v) => eq.push(v.clone()),
                None => break,
            }
        }
        let candidates_m = if eq.is_empty() {
            [0usize, 0usize]
        } else {
            [eq.len(), 0usize]
        };
        for &m in &candidates_m {
            if !range_filters_covered_by(&cols[..m]) {
                if m == 0 {
                    break;
                }
                continue;
            }
            let Some(reverse) = crate::plan::match_ordered_direction(def, idx, m, &order_cols)
            else {
                if m == 0 {
                    break;
                }
                continue;
            };
            let range = if m > 0 {
                let index_cols = idx.ordered_index_columns(def);
                match KeyRange::index_prefix(&index_cols, &eq[..m]) {
                    Ok(r) => r,
                    Err(_) => continue,
                }
            } else {
                KeyRange::all()
            };
            if range.is_empty() {
                return Some(OrderedTopNPlan {
                    ordered_name: idx.name.clone(),
                    json_name: json_idx_name.to_owned(),
                    page_ids: Vec::new(),
                    covered_cols: Vec::new(),
                    covered_tuples: Vec::new(),
                    limit,
                    offset,
                });
            }
            matches.push((idx, reverse, range, m));
            break;
        }
    }

    let best: Option<(u64, &IndexDef, bool, KeyRange, usize)> = match matches.len() {
        0 => None,
        1 => {
            let (idx, reverse, range, m) = matches.pop().expect("len == 1");
            Some((table_rows, idx, reverse, range, m))
        }
        _ => {
            let mut chosen: Option<(u64, &IndexDef, bool, KeyRange, usize)> = None;
            for (idx, reverse, range, m) in matches {
                let est_rows = if m > 0 {
                    reader
                        .ordered_range_estimate(idx.id, &range)
                        .map_or(table_rows, |e| e.min(table_rows))
                } else {
                    table_rows
                };
                if chosen.as_ref().is_none_or(|(b, _, _, _, _)| est_rows < *b) {
                    chosen = Some((est_rows, idx, reverse, range, m));
                }
            }
            chosen
        }
    };

    if let Some((range_rows, idx, reverse, range, eq_m)) = best {
        let kept = cands.len().max(1);
        let denom_rows = if scalar_exact_in_cands || eq_m == 0 {
            range_rows
        } else {
            table_rows
        };
        let expected = ((take_n as u64).saturating_mul(denom_rows) / kept).min(range_rows);
        if expected <= kept.saturating_mul(4).max(4_096) {
            let bound = usize::try_from(
                expected
                    .saturating_mul(4)
                    .max(4_096)
                    .min(range_rows.max(4_096)),
            )
            .unwrap_or(usize::MAX);
            if let Ok(Some(mut entries)) = reader.index_entries_within_range(
                idx.id,
                &range,
                reverse,
                take_n,
                eq_m + order_cols.len(),
                cands,
                bound,
            ) {
                entries.truncate(take_n);
                let mut page_ids = Vec::with_capacity(entries.len().saturating_sub(offset));
                let mut covered_tuples = Vec::with_capacity(entries.len().saturating_sub(offset));
                for (tuple, id) in entries.into_iter().skip(offset) {
                    page_ids.push(id);
                    covered_tuples.push(tuple);
                }
                return Some(OrderedTopNPlan {
                    ordered_name: idx.name.clone(),
                    json_name: json_idx_name.to_owned(),
                    page_ids,
                    covered_cols: idx.ordered_columns().to_vec(),
                    covered_tuples,
                    limit,
                    offset,
                });
            }
        }
    }

    // 2. Fallback: Primary Key walk when all `range_filters` are already covered in `cands` and
    // `order_cols` matches the table's PK in uniform direction.
    if range_filters_covered_by(&[]) && !def.primary_key.is_empty() {
        let pk = &def.primary_key;
        let mut matched_pk = 0usize;
        let mut pk_desc: Option<bool> = None;
        for (i, &(cid, order)) in order_cols.iter().enumerate() {
            if i >= pk.len() || cid != pk[i] {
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
        if matched_pk > 0 && (matched_pk == pk.len() || matched_pk == order_cols.len()) {
            let kept = cands.len().max(1);
            let expected = (take_n as u64).saturating_mul(table_rows) / kept;
            if expected <= kept.saturating_mul(4).max(4_096) {
                let bound = usize::try_from(
                    expected
                        .saturating_mul(4)
                        .max(4_096)
                        .min(table_rows.max(4_096)),
                )
                .unwrap_or(usize::MAX);
                if let Ok(Some(ids)) =
                    reader.key_entries_within(tid, pk_desc.unwrap_or(false), take_n, cands, bound)
                {
                    let page_ids: Vec<RowId> = ids.into_iter().skip(offset).collect();
                    return Some(OrderedTopNPlan {
                        ordered_name: "PRIMARY".to_owned(),
                        json_name: json_idx_name.to_owned(),
                        page_ids,
                        covered_cols: Vec::new(),
                        covered_tuples: Vec::new(),
                        limit,
                        offset,
                    });
                }
            }
        }
    }

    None
}

/// Whether `select` calls a JSON extractor anywhere.
pub(super) fn select_has_json_extract(select: &SelectStmt) -> bool {
    fn has(e: &SqlExpr) -> bool {
        if let SqlExpr::Func { name, .. } = e
            && json_func_target_type(name).is_some()
        {
            return true;
        }
        let mut found = false;
        e.for_each_child(|c| found = found || has(c));
        found
    }
    select.items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => has(expr),
        _ => false,
    }) || select.filter.as_ref().is_some_and(has)
        || select.group_by.iter().any(has)
        || select.having.as_ref().is_some_and(has)
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => has(e),
            _ => false,
        })
}

/// A [`JsonSubcolPlan`] read as the pushdown table: `needed_cols`, then one computed column per
/// `json_projs` entry.
struct JsonScan {
    plan: JsonSubcolPlan,
    limit_hint: Option<usize>,
}

impl<R: Reader> super::subquery::virtual_reader::LazySource<R> for JsonScan {
    fn open<'r>(
        &'r self,
        reader: &'r R,
        columns: Vec<ColumnId>,
    ) -> Result<crate::reader::Batches<'r>> {
        let positions = super::pushdown::layout_positions(
            &columns,
            &self.plan.needed_cols,
            self.plan.def.columns.len(),
        )?;
        let batches: crate::reader::Batches<'r> = match &self.plan.ordered_top_n {
            Some(top_n) if top_n.page_ids.is_empty() => Box::new(std::iter::empty()),
            Some(top_n) => Box::new(std::iter::once(self.plan.top_n_batch(reader, top_n))),
            None => self.plan.open_batches(reader, self.limit_hint)?,
        };
        Ok(super::pushdown::project(batches, positions))
    }
}

/// The JSON pushdown of `select`, when the planner picks one: shredded subcolumns,
/// `JsonBitmap` candidates or an ordered top-N walk.
pub(super) fn pushdown<'a, R: Reader + 'a>(
    reader: &R,
    select: &SelectStmt,
) -> Result<Option<super::pushdown::Pushed<'a, R>>> {
    use crate::plan::optimizer::{OptimizeTarget, SqlPhysicalPlan, optimize_sql_physical};
    let is_agg = super::expr_eval::select_is_aggregate(select);
    let target = if is_agg {
        OptimizeTarget::JsonAgg
    } else {
        OptimizeTarget::JsonScan
    };
    let mut plan = match optimize_sql_physical(reader, select, target, false)? {
        SqlPhysicalPlan::JsonBitmapScan { plan } | SqlPhysicalPlan::JsonBitmapAgg { plan } => *plan,
        _ => return Ok(None),
    };
    let plan_line = plan.plan_line();
    let qualifier = plan.qualifier.clone();
    let base_len = plan.def.columns.len();
    let mut rewritten = {
        let plan = &plan;
        let mut subst = |e: &SqlExpr| -> Result<Option<SqlExpr>> {
            Ok(plan
                .json_proj_of(e)
                .map(|k| super::pushdown::computed_ref(&qualifier, k)))
        };
        super::pushdown::rewrite_select(
            select,
            &plan.def,
            &qualifier,
            plan.post_filter.as_ref(),
            &mut subst,
        )?
    };
    if plan.ordered_top_n.is_some() {
        // The walk already skipped `OFFSET`.
        rewritten.offset = None;
    }
    let computed: Vec<DataType> = plan.json_projs.iter().map(|jp| jp.target_type).collect();
    let def = super::pushdown::overlay_def(&plan.def, &computed);
    plan.needed_cols = super::pushdown::referenced_columns(&rewritten, &plan.def, &qualifier)
        .into_iter()
        .filter(|c| c.index() < base_len)
        .collect();
    let limit_hint = if !is_agg && select.order_by.is_empty() && !select.distinct {
        select
            .limit
            .map(|l| select.offset.unwrap_or(0).saturating_add(l))
    } else {
        None
    };
    Ok(Some(super::pushdown::Pushed {
        def,
        source: Box::new(JsonScan { plan, limit_hint }),
        select: rewritten,
        plan_line,
        rows_final: false,
    }))
}
