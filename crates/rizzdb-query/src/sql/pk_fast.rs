//! Primary-key point, `IN`-list, and range scan fast-paths (`ADR-0062`).

use super::dml::resolve_arg;
use super::*;

#[derive(Clone, Debug)]
pub(super) enum SelectFastPath {
    Point(PkSelectFastPath),
    InList(PkInListFastPath),
    Range(PkRangeFastPath),
}

/// Pre-analyzed shape of `SELECT <cols> FROM <table> WHERE <col> = $N | <lit>` (single-table,
/// no joins/grouping/ordering) so repeated OLTP point reads skip binder, optimizer, and planner.
#[derive(Clone, Debug)]
pub(super) struct PkSelectFastPath {
    table: String,
    key_col: String,
    key_arg: SqlArg,
    /// `None` for `*`, or `Some(vec![(col_name, output_name)])`.
    projection: Option<Vec<(String, String)>>,
    limit_zero: bool,
}

/// Pre-analyzed shape of `SELECT <cols> FROM <table> WHERE <col> IN (<lit|$N>, ...)` (or an
/// equivalent `OR` tree of equalities on one column, single-table, no joins/grouping/ordering)
/// so batched PK lookups skip AST substitution, binder, optimizer, and planner.
#[derive(Clone, Debug)]
pub(super) struct PkInListFastPath {
    table: String,
    key_col: String,
    key_args: Vec<SqlArg>,
    /// `None` for `*`, or `Some(vec![(col_name, output_name)])`.
    projection: Option<Vec<(String, String)>>,
    limit_zero: bool,
}

#[derive(Clone, Debug)]
enum ArgBound {
    Unbounded,
    Included(SqlArg),
    Excluded(SqlArg),
}

/// Pre-analyzed shape of `SELECT <cols> FROM <table> WHERE <col> >= $1 AND <col> < $2 [ORDER BY
/// <col> ASC] [LIMIT N] [OFFSET M]` (single-table, no joins/grouping/distinct) so repeated OLTP
/// range scans skip binder, optimizer, and planner.
#[derive(Clone, Debug)]
pub(super) struct PkRangeFastPath {
    table: String,
    key_col: String,
    lower: ArgBound,
    upper: ArgBound,
    /// `None` for `*`, or `Some(vec![(col_name, output_name)])`.
    projection: Option<Vec<(String, String)>>,
    limit: Option<usize>,
    offset: usize,
}

/// Whether `select` outputs only plain columns (and orders by them): the shape a key lookup
/// answers without evaluating expressions.
fn outputs_plain_columns(select: &SelectStmt) -> bool {
    select
        .items
        .iter()
        .all(|it| !matches!(it, SelectItem::Expr { .. }))
        && select
            .order_by
            .iter()
            .all(|o| !matches!(o.target, crate::sql::parser::OrderTarget::Expr(_)))
}

pub(super) fn analyze_pk_select(select: &SelectStmt) -> Option<PkSelectFastPath> {
    if select.distinct
        || select.offset.is_some()
        || select.having.is_some()
        || !select.joins.is_empty()
        || !select.group_by.is_empty()
        || !select.order_by.is_empty()
        || subquery::select_has_subqueries(select)
        || !outputs_plain_columns(select)
    {
        return None;
    }
    let from = select.from.as_ref()?;
    let SqlExpr::Cmp(crate::CmpOp::Eq, lhs, rhs) = select.filter.as_ref()? else {
        return None;
    };
    let (col_ref, key_arg) =
        match (lhs.as_ref(), rhs.as_ref()) {
            (SqlExpr::Column(c), SqlExpr::Param(idx))
            | (SqlExpr::Param(idx), SqlExpr::Column(c)) => (c, SqlArg::Param(*idx)),
            (SqlExpr::Column(c), SqlExpr::Literal(v))
            | (SqlExpr::Literal(v), SqlExpr::Column(c)) => (c, SqlArg::Literal(v.clone())),
            _ => return None,
        };
    if let Some(t) = &col_ref.table {
        let alias = from.alias.as_deref().unwrap_or(&from.name);
        if t != alias {
            return None;
        }
    }
    let projection = if select.items.len() == 1 && matches!(select.items[0], SelectItem::Wildcard) {
        None
    } else {
        let mut cols = Vec::with_capacity(select.items.len());
        for item in &select.items {
            match item {
                SelectItem::Column { col, alias } => {
                    if let Some(t) = &col.table {
                        let table_alias = from.alias.as_deref().unwrap_or(&from.name);
                        if t != table_alias {
                            return None;
                        }
                    }
                    let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                    cols.push((col.column.clone(), out_name));
                }
                _ => return None,
            }
        }
        Some(cols)
    };
    Some(PkSelectFastPath {
        table: from.name.clone(),
        key_col: col_ref.column.clone(),
        key_arg,
        projection,
        limit_zero: select.limit == Some(0),
    })
}

pub(super) fn try_exec_pk_select(
    reader: &impl Reader,
    fp: &PkSelectFastPath,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    let table_id = reader.table_id(&fp.table)?;
    let def = reader.table_def(table_id)?;
    if def.primary_key.len() != 1 {
        return Ok(None);
    }
    let pk_col = &def.columns[def.primary_key[0].index()];
    if pk_col.name != fp.key_col {
        return Ok(None);
    }
    let key_val = resolve_arg(&fp.key_arg, params)?;
    if matches!(key_val, Value::Null) {
        // SQL `pk = NULL` evaluates to UNKNOWN -> 0 rows.
        let out_cols = resolve_fast_path_columns(&def, fp.projection.as_deref())?;
        let meta = out_cols
            .into_iter()
            .map(|(_, name, dt)| (name, dt))
            .collect();
        return Ok(Some(ResultSet::from_rows(meta, Vec::new())));
    }
    if !pk_col.data_type.admits(&key_val) {
        // Fall back to full binder for type-mismatch diagnostics.
        return Ok(None);
    }
    let out_cols = resolve_fast_path_columns(&def, fp.projection.as_deref())?;
    let meta: Vec<(String, rizzdb_core::DataType)> = out_cols
        .iter()
        .map(|(_, name, dt)| (name.clone(), *dt))
        .collect();
    let crate::plan::optimizer::SqlPhysicalPlan::PkPoint {
        table_id,
        key,
        projection,
        schema,
        limit_zero,
        ..
    } = crate::plan::optimizer::finalize_sql_physical_plan(
        crate::plan::optimizer::SqlPhysicalPlan::PkPoint {
            table_id,
            def,
            key: key_val,
            projection: out_cols,
            schema: meta,
            limit_zero: fp.limit_zero,
        },
    )?
    else {
        unreachable!("finalize_sql_physical_plan preserves PkPoint variant");
    };
    if limit_zero || matches!(key, Value::Null) {
        return Ok(Some(ResultSet::from_rows(schema, Vec::new())));
    }
    let col_ids: Vec<ColumnId> = projection.iter().map(|(id, _, _)| *id).collect();
    let Some((_, vals)) = reader.get_by_pk_projected(table_id, &[key], &col_ids)? else {
        return Ok(Some(ResultSet::new(schema, Vec::new())));
    };
    let mut cols: Vec<rizzdb_core::Column> = Vec::with_capacity(vals.len());
    for ((_, _, dt), v) in projection.iter().zip(&vals) {
        let mut col = rizzdb_core::Column::with_capacity(*dt, 1);
        col.push(v);
        cols.push(col);
    }
    let batch = rizzdb_core::ResultBatch::new(cols);
    crate::budget::charge_result(&batch);
    crate::budget::check()?;
    Ok(Some(ResultSet::new(schema, vec![batch])))
}

fn collect_eq_or_args(
    expr: &SqlExpr,
    from: &TableRef,
    key_col: &mut Option<String>,
    out: &mut Vec<SqlArg>,
) -> bool {
    match expr {
        SqlExpr::Or(lhs, rhs) => {
            collect_eq_or_args(lhs, from, key_col, out)
                && collect_eq_or_args(rhs, from, key_col, out)
        }
        SqlExpr::Cmp(crate::CmpOp::Eq, lhs, rhs) => {
            let (col_ref, arg) = match (lhs.as_ref(), rhs.as_ref()) {
                (SqlExpr::Column(c), SqlExpr::Param(idx))
                | (SqlExpr::Param(idx), SqlExpr::Column(c)) => (c, SqlArg::Param(*idx)),
                (SqlExpr::Column(c), SqlExpr::Literal(v))
                | (SqlExpr::Literal(v), SqlExpr::Column(c)) => (c, SqlArg::Literal(v.clone())),
                _ => return false,
            };
            if !col_matches_table(col_ref, from) {
                return false;
            }
            match key_col {
                None => *key_col = Some(col_ref.column.clone()),
                Some(existing) if existing == &col_ref.column => {}
                Some(_) => return false,
            }
            out.push(arg);
            true
        }
        _ => false,
    }
}

pub(super) fn analyze_pk_in_list(select: &SelectStmt) -> Option<PkInListFastPath> {
    if select.distinct
        || select.offset.is_some()
        || select.having.is_some()
        || !select.joins.is_empty()
        || !select.group_by.is_empty()
        || !select.order_by.is_empty()
        || select.limit.is_some_and(|n| n > 0)
        || subquery::select_has_subqueries(select)
        || !outputs_plain_columns(select)
    {
        return None;
    }
    let from = select.from.as_ref()?;
    let filter = select.filter.as_ref()?;
    if !matches!(filter, SqlExpr::Or(_, _)) {
        return None;
    }
    let mut key_col = None;
    let mut key_args = Vec::new();
    if !collect_eq_or_args(filter, from, &mut key_col, &mut key_args) {
        return None;
    }
    let key_col = key_col?;
    if key_args.len() < 2 {
        return None;
    }
    let projection = if select.items.len() == 1 && matches!(select.items[0], SelectItem::Wildcard) {
        None
    } else {
        let mut cols = Vec::with_capacity(select.items.len());
        for item in &select.items {
            match item {
                SelectItem::Column { col, alias } => {
                    if !col_matches_table(col, from) {
                        return None;
                    }
                    let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                    cols.push((col.column.clone(), out_name));
                }
                _ => return None,
            }
        }
        Some(cols)
    };
    Some(PkInListFastPath {
        table: from.name.clone(),
        key_col,
        key_args,
        projection,
        limit_zero: select.limit == Some(0),
    })
}

pub(super) fn try_stream_pk_in_list(
    reader: &impl Reader,
    fp: &PkInListFastPath,
    params: &[Value],
    mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    let table_id = reader.table_id(&fp.table)?;
    let def = reader.table_def(table_id)?;
    if def.primary_key.len() != 1 {
        return Ok(None);
    }
    let pk_col = &def.columns[def.primary_key[0].index()];
    if pk_col.name != fp.key_col {
        return Ok(None);
    }
    crate::budget::check_cancel()?;
    let mut key_guard = crate::budget::BudgetGuard::new();
    let metered = crate::budget::metered();
    let init_cap = fp.key_args.len().min(crate::plan::MAX_POINT_KEYS + 1);
    if metered {
        key_guard.reserve(
            init_cap.saturating_mul(std::mem::size_of::<Value>() + std::mem::size_of::<Key>() + 16),
        )?;
    }
    let mut seen = std::collections::HashSet::with_capacity(init_cap);
    let mut keys = Vec::with_capacity(init_cap);
    for (i, arg) in fp.key_args.iter().enumerate() {
        if i & 0x3ff == 0 {
            crate::budget::check_cancel()?;
        }
        let val = resolve_arg(arg, params)?;
        if matches!(val, Value::Null) {
            continue;
        }
        if matches!(val, Value::Float64(x) if x.get().is_nan()) || !pk_col.data_type.admits(&val) {
            return Ok(None);
        }
        let encoded = Key::encode(&def, std::slice::from_ref(&val))?;
        let enc_bytes = encoded.as_bytes().len();
        if seen.insert(encoded) {
            // For very large lists, defer to the cost-based planner so it can prefer a full scan
            // when scanning the table is cheaper than per-key point reads.
            if keys.len() >= crate::plan::MAX_POINT_KEYS {
                return Ok(None);
            }
            if metered {
                key_guard.reserve(enc_bytes.saturating_add(crate::budget::value_bytes(&val)))?;
            }
            keys.push(val);
        }
    }
    let out_cols = resolve_fast_path_columns(&def, fp.projection.as_deref())?;
    let meta: Vec<(String, rizzdb_core::DataType)> = out_cols
        .iter()
        .map(|(_, name, dt)| (name.clone(), *dt))
        .collect();
    let crate::plan::optimizer::SqlPhysicalPlan::PkInList {
        table_id,
        keys,
        projection,
        schema,
        limit_zero,
        ..
    } = crate::plan::optimizer::finalize_sql_physical_plan(
        crate::plan::optimizer::SqlPhysicalPlan::PkInList {
            table_id,
            def,
            keys,
            projection: out_cols,
            schema: meta,
            limit_zero: fp.limit_zero,
        },
    )?
    else {
        unreachable!("finalize_sql_physical_plan preserves PkInList variant");
    };
    sink(StreamItem::Columns(&schema))?;
    if limit_zero || keys.is_empty() {
        return Ok(Some(0));
    }
    let col_ids: Vec<ColumnId> = projection.iter().map(|(id, _, _)| *id).collect();
    let mut total_emitted = 0usize;
    for key_chunk in keys.chunks(256) {
        crate::budget::check_cancel()?;
        let batch = reader.get_many_by_pk_batch(table_id, key_chunk, &col_ids)?;
        if batch.is_empty() {
            continue;
        }
        let rb = rizzdb_core::ResultBatch::new(batch.columns);
        total_emitted += rb.len();
        sink(StreamItem::Batch(rb))?;
    }
    Ok(Some(total_emitted))
}

fn try_exec_pk_in_list(
    reader: &impl Reader,
    fp: &PkInListFastPath,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    let mut meta_out = Vec::new();
    let mut batches = Vec::new();
    let Some(_) = try_stream_pk_in_list(reader, fp, params, |item| match item {
        StreamItem::Columns(meta) => {
            meta_out = meta.to_vec();
            Ok(())
        }
        StreamItem::Batch(batch) => {
            crate::budget::charge_result(&batch);
            crate::budget::check()?;
            batches.push(batch);
            Ok(())
        }
    })?
    else {
        return Ok(None);
    };
    Ok(Some(ResultSet::new(meta_out, batches)))
}

pub(super) fn try_exec_fast_path(
    reader: &impl Reader,
    fp: &SelectFastPath,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    crate::ExecCtx::current().check_cancel()?;
    match fp {
        SelectFastPath::Point(p) => try_exec_pk_select(reader, p, params),
        SelectFastPath::InList(l) => try_exec_pk_in_list(reader, l, params),
        SelectFastPath::Range(r) => try_exec_pk_range(reader, r, params),
    }
}

fn col_matches_table(col: &ColRef, from: &TableRef) -> bool {
    match &col.table {
        None => true,
        Some(t) => {
            let alias = from.alias.as_deref().unwrap_or(&from.name);
            t == alias
        }
    }
}

/// Extracts `(col_name, is_lower, inclusive, arg)` from a single range comparison.
fn extract_range_cmp(expr: &SqlExpr, from: &TableRef) -> Option<(String, bool, bool, SqlArg)> {
    let SqlExpr::Cmp(op, lhs, rhs) = expr else {
        return None;
    };
    let (col_ref, arg, flipped) = match (lhs.as_ref(), rhs.as_ref()) {
        (SqlExpr::Column(c), SqlExpr::Param(idx)) => (c, SqlArg::Param(*idx), false),
        (SqlExpr::Column(c), SqlExpr::Literal(v)) => (c, SqlArg::Literal(v.clone()), false),
        (SqlExpr::Param(idx), SqlExpr::Column(c)) => (c, SqlArg::Param(*idx), true),
        (SqlExpr::Literal(v), SqlExpr::Column(c)) => (c, SqlArg::Literal(v.clone()), true),
        _ => return None,
    };
    if !col_matches_table(col_ref, from) {
        return None;
    }
    let effective = if flipped {
        match op {
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
            CmpOp::Eq | CmpOp::Ne => return None,
        }
    } else {
        *op
    };
    let (is_lower, inclusive) = match effective {
        CmpOp::Ge => (true, true),
        CmpOp::Gt => (true, false),
        CmpOp::Le => (false, true),
        CmpOp::Lt => (false, false),
        CmpOp::Eq | CmpOp::Ne => return None,
    };
    Some((col_ref.column.clone(), is_lower, inclusive, arg))
}

pub(super) fn analyze_pk_range(select: &SelectStmt) -> Option<PkRangeFastPath> {
    if select.distinct
        || select.having.is_some()
        || !select.joins.is_empty()
        || !select.group_by.is_empty()
        || subquery::select_has_subqueries(select)
        || !outputs_plain_columns(select)
    {
        return None;
    }
    let from = select.from.as_ref()?;
    let filter = select.filter.as_ref()?;
    let (key_col, lower, upper) = match filter {
        SqlExpr::And(lhs, rhs) => {
            let (c1, lo1, inc1, arg1) = extract_range_cmp(lhs, from)?;
            let (c2, lo2, inc2, arg2) = extract_range_cmp(rhs, from)?;
            if c1 != c2 || lo1 == lo2 {
                return None;
            }
            let make_bound = |inc: bool, arg: SqlArg| {
                if inc {
                    ArgBound::Included(arg)
                } else {
                    ArgBound::Excluded(arg)
                }
            };
            if lo1 {
                (c1, make_bound(inc1, arg1), make_bound(inc2, arg2))
            } else {
                (c1, make_bound(inc2, arg2), make_bound(inc1, arg1))
            }
        }
        other => {
            let (col, is_lower, inc, arg) = extract_range_cmp(other, from)?;
            let b = if inc {
                ArgBound::Included(arg)
            } else {
                ArgBound::Excluded(arg)
            };
            if is_lower {
                (col, b, ArgBound::Unbounded)
            } else {
                (col, ArgBound::Unbounded, b)
            }
        }
    };
    if !select.order_by.is_empty() {
        if select.order_by.len() != 1 {
            return None;
        }
        let o = &select.order_by[0];
        let OrderTarget::Col(ref col) = o.target else {
            return None;
        };
        if o.order.is_desc() || !col_matches_table(col, from) || col.column != key_col {
            return None;
        }
        // PostgreSQL resolves unqualified `ORDER BY <name>` against SELECT output aliases before
        // base-table columns (`SELECT v AS id FROM t WHERE id >= 1 ORDER BY id`). Decline the
        // PK-order fast path whenever an output alias matches `col.column` unless it uniquely
        // names the PK column itself.
        if col.table.is_none() {
            let mut alias_matches = 0usize;
            for item in &select.items {
                match item {
                    SelectItem::Column {
                        col: src,
                        alias: Some(a),
                    } if *a == col.column => {
                        alias_matches += 1;
                        if !col_matches_table(src, from) || src.column != key_col {
                            return None;
                        }
                    }
                    SelectItem::Expr { alias: Some(a), .. }
                    | SelectItem::Agg { alias: Some(a), .. }
                        if *a == col.column =>
                    {
                        return None;
                    }
                    _ => {}
                }
            }
            if alias_matches > 1 {
                return None;
            }
        }
    }
    let projection = if select.items.len() == 1 && matches!(select.items[0], SelectItem::Wildcard) {
        None
    } else {
        let mut cols = Vec::with_capacity(select.items.len());
        for item in &select.items {
            match item {
                SelectItem::Column { col, alias } => {
                    if !col_matches_table(col, from) {
                        return None;
                    }
                    let out_name = alias.clone().unwrap_or_else(|| col.column.clone());
                    cols.push((col.column.clone(), out_name));
                }
                _ => return None,
            }
        }
        Some(cols)
    };
    Some(PkRangeFastPath {
        table: from.name.clone(),
        key_col,
        lower,
        upper,
        projection,
        limit: select.limit,
        offset: select.offset.unwrap_or(0),
    })
}

pub(super) fn try_stream_pk_range(
    reader: &impl Reader,
    fp: &PkRangeFastPath,
    params: &[Value],
    mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    let table_id = reader.table_id(&fp.table)?;
    let def = reader.table_def(table_id)?;
    if def.primary_key.len() != 1 {
        return Ok(None);
    }
    let pk_col = &def.columns[def.primary_key[0].index()];
    if pk_col.name != fp.key_col {
        return Ok(None);
    }
    let encode_bound = |b: &ArgBound| -> Result<Option<Option<Bound<Key>>>> {
        // Outer Option: None => fallback to full planner (type mismatch / NaN).
        // Inner Option: None => SQL NULL comparison => 0 rows.
        let (arg, included) = match b {
            ArgBound::Unbounded => return Ok(Some(Some(Bound::Unbounded))),
            ArgBound::Included(a) => (a, true),
            ArgBound::Excluded(a) => (a, false),
        };
        let val = resolve_arg(arg, params)?;
        if matches!(val, Value::Null) {
            return Ok(Some(None));
        }
        if matches!(val, Value::Float64(x) if x.get().is_nan()) || !pk_col.data_type.admits(&val) {
            return Ok(None);
        }
        let key = Key::encode(&def, &[val])?;
        Ok(Some(Some(if included {
            Bound::Included(key)
        } else {
            Bound::Excluded(key)
        })))
    };
    let Some(lower_opt) = encode_bound(&fp.lower)? else {
        return Ok(None);
    };
    let Some(upper_opt) = encode_bound(&fp.upper)? else {
        return Ok(None);
    };
    let out_cols = resolve_fast_path_columns(&def, fp.projection.as_deref())?;
    let meta: Vec<(String, rizzdb_core::DataType)> = out_cols
        .iter()
        .map(|(_, name, dt)| (name.clone(), *dt))
        .collect();
    let (Some(lower), Some(upper)) = (lower_opt, upper_opt) else {
        sink(StreamItem::Columns(&meta))?;
        return Ok(Some(0));
    };
    let range = KeyRange { lower, upper };
    let crate::plan::optimizer::SqlPhysicalPlan::PkRange {
        table_id,
        def,
        range,
        projection,
        schema,
        limit,
        offset,
    } = crate::plan::optimizer::finalize_sql_physical_plan(
        crate::plan::optimizer::SqlPhysicalPlan::PkRange {
            table_id,
            def,
            range,
            projection: out_cols,
            schema: meta,
            limit: fp.limit,
            offset: fp.offset,
        },
    )?
    else {
        unreachable!("finalize_sql_physical_plan preserves PkRange variant");
    };
    sink(StreamItem::Columns(&schema))?;
    if limit == Some(0) || range.is_empty() {
        return Ok(Some(0));
    }
    let out_cols = projection;
    let limit_hint = limit.map(|lim| offset.saturating_add(lim));
    let mut remaining_offset = offset;
    let mut remaining_limit = limit;
    let mut total_emitted = 0usize;
    reader.scan_range_chunks(table_id, &range, limit_hint, &mut |chunk| {
        crate::budget::check_cancel()?;
        if chunk.is_empty() {
            return Ok(true);
        }
        let mut chunk_guard = crate::budget::BudgetGuard::new();
        if crate::budget::metered() {
            let mut chunk_bytes = chunk
                .len()
                .saturating_mul(std::mem::size_of::<rizzdb_core::RowId>() + 32);
            for (i, (_, row)) in chunk.iter().enumerate() {
                if i & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                for v in row.values() {
                    chunk_bytes = chunk_bytes.saturating_add(crate::budget::value_bytes(v));
                }
            }
            chunk_guard.reserve(chunk_bytes)?;
        }
        let skip = remaining_offset.min(chunk.len());
        remaining_offset -= skip;
        let avail = chunk.len() - skip;
        if avail == 0 {
            return Ok(true);
        }
        let take = match remaining_limit {
            Some(rem) => rem.min(avail),
            None => avail,
        };
        if take == 0 {
            return Ok(false);
        }
        // Push directly into columnar `Column`s (zero intermediate `Vec<Vec<Value>>`
        // allocations and zero `Value::clone` on the range-scan SQL fast path).
        let mut cols: Vec<rizzdb_core::Column> = out_cols
            .iter()
            .map(|(_, _, dt)| rizzdb_core::Column::with_capacity(*dt, take))
            .collect();
        for (i, (_, row)) in chunk.into_iter().skip(skip).take(take).enumerate() {
            if i & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            for (col, (id, _, _)) in cols.iter_mut().zip(&out_cols) {
                col.push(row.slot(&def, *id));
            }
        }
        let batch = rizzdb_core::ResultBatch::new(cols);
        drop(chunk_guard);
        total_emitted += take;
        if let Some(rem) = &mut remaining_limit {
            *rem -= take;
        }
        sink(StreamItem::Batch(batch))?;
        Ok(remaining_limit != Some(0))
    })?;
    Ok(Some(total_emitted))
}

fn try_exec_pk_range(
    reader: &impl Reader,
    fp: &PkRangeFastPath,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    let mut meta_out = Vec::new();
    let mut batches = Vec::new();
    let Some(_) = try_stream_pk_range(reader, fp, params, |item| match item {
        StreamItem::Columns(meta) => {
            meta_out = meta.to_vec();
            Ok(())
        }
        StreamItem::Batch(batch) => {
            crate::budget::charge_result(&batch);
            crate::budget::check()?;
            batches.push(batch);
            Ok(())
        }
    })?
    else {
        return Ok(None);
    };
    Ok(Some(ResultSet::new(meta_out, batches)))
}

fn resolve_fast_path_columns(
    def: &rizzdb_core::TableDef,
    projection: Option<&[(String, String)]>,
) -> Result<Vec<(ColumnId, String, rizzdb_core::DataType)>> {
    match projection {
        None => Ok(def
            .live_columns()
            .map(|(id, c)| (id, c.name.clone(), c.data_type))
            .collect()),
        Some(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (col_name, out_name) in items {
                let id = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                let display = if out_name.eq_ignore_ascii_case(&def.columns[id.index()].name)
                    && out_name == col_name
                {
                    def.columns[id.index()].name.clone()
                } else {
                    out_name.clone()
                };
                out.push((id, display, def.columns[id.index()].data_type));
            }
            Ok(out)
        }
    }
}
