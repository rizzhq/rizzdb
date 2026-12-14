//! Primary-key point, `IN`-list, and range scan fast-paths (`ADR-0062`). The statement's shape
//! and the resolution of its column names are `rizzdb_sql::key_lookup`'s, so the shortcut names
//! every column as the binder does (ADR-0068).

use rizzdb_sql::key_lookup::{ArgBound, KeyArgs, KeyLookup, ResolvedLookup};

use super::dml::resolve_arg;
use super::*;

/// A prepared `SELECT` that a primary-key point read, batch of point reads or range scan
/// answers, skipping binder, optimizer and planner.
#[derive(Clone, Debug)]
pub(super) enum SelectFastPath {
    Point(KeyLookup),
    InList(KeyLookup),
    Range(KeyLookup),
}

impl SelectFastPath {
    pub(super) fn analyze(select: &SelectStmt) -> Option<Self> {
        let lookup = KeyLookup::analyze(select)?;
        Some(match lookup.args() {
            KeyArgs::Point(_) => Self::Point(lookup),
            KeyArgs::InList(_) => Self::InList(lookup),
            KeyArgs::Range { .. } => Self::Range(lookup),
        })
    }
}

/// `fp`'s table, its definition and `fp` resolved against it, when the shortcut applies.
fn resolve(
    reader: &impl Reader,
    fp: &KeyLookup,
) -> Result<
    Option<(
        rizzdb_core::TableId,
        std::sync::Arc<TableDef>,
        ResolvedLookup,
    )>,
> {
    let table_id = reader.table_id(fp.table())?;
    let def = reader.table_def(table_id)?;
    Ok(fp.resolve(&def)?.map(|r| (table_id, def, r)))
}

fn schema_of(r: &ResolvedLookup) -> Vec<(String, rizzdb_core::DataType)> {
    r.projection
        .iter()
        .map(|(_, name, dt)| (name.clone(), *dt))
        .collect()
}

pub(super) fn try_exec_pk_select(
    reader: &impl Reader,
    fp: &KeyLookup,
    params: &[Value],
) -> Result<Option<ResultSet>> {
    let KeyArgs::Point(key_arg) = fp.args() else {
        return Ok(None);
    };
    let Some((table_id, def, resolved)) = resolve(reader, fp)? else {
        return Ok(None);
    };
    let pk_col = &def.columns[resolved.key.index()];
    let key_val = resolve_arg(key_arg, params)?;
    if matches!(key_val, Value::Null) {
        // SQL `pk = NULL` evaluates to UNKNOWN -> 0 rows.
        return Ok(Some(ResultSet::from_rows(schema_of(&resolved), Vec::new())));
    }
    if !pk_col.data_type.admits(&key_val) {
        // Fall back to full binder for type-mismatch diagnostics.
        return Ok(None);
    }
    let meta = schema_of(&resolved);
    let out_cols = resolved.projection;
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
            limit_zero: fp.limit() == Some(0),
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

pub(super) fn try_stream_pk_in_list(
    reader: &impl Reader,
    fp: &KeyLookup,
    params: &[Value],
    mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    let KeyArgs::InList(key_args) = fp.args() else {
        return Ok(None);
    };
    let Some((table_id, def, resolved)) = resolve(reader, fp)? else {
        return Ok(None);
    };
    let pk_col = &def.columns[resolved.key.index()];
    crate::budget::check_cancel()?;
    let mut key_guard = crate::budget::BudgetGuard::new();
    let metered = crate::budget::metered();
    let init_cap = key_args.len().min(crate::plan::MAX_POINT_KEYS + 1);
    if metered {
        key_guard.reserve(
            init_cap.saturating_mul(std::mem::size_of::<Value>() + std::mem::size_of::<Key>() + 16),
        )?;
    }
    let mut seen = std::collections::HashSet::with_capacity(init_cap);
    let mut keys = Vec::with_capacity(init_cap);
    for (i, arg) in key_args.iter().enumerate() {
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
    let meta = schema_of(&resolved);
    let out_cols = resolved.projection;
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
            limit_zero: fp.limit() == Some(0),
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
    fp: &KeyLookup,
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

pub(super) fn try_stream_pk_range(
    reader: &impl Reader,
    fp: &KeyLookup,
    params: &[Value],
    mut sink: impl FnMut(StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    let KeyArgs::Range { lower, upper } = fp.args() else {
        return Ok(None);
    };
    let Some((table_id, def, resolved)) = resolve(reader, fp)? else {
        return Ok(None);
    };
    let pk_col = &def.columns[resolved.key.index()];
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
    let Some(lower_opt) = encode_bound(lower)? else {
        return Ok(None);
    };
    let Some(upper_opt) = encode_bound(upper)? else {
        return Ok(None);
    };
    let meta = schema_of(&resolved);
    let out_cols = resolved.projection;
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
            limit: fp.limit(),
            offset: fp.offset(),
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
    fp: &KeyLookup,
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
