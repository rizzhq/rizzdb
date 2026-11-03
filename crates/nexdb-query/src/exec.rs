//! Execution (Phase 6 spec, "Scans", "Operators"): scan to a `Batch` in `RowId` order, filter
//! to a selection vector, aggregate or project, sort, limit.

use std::cmp::Ordering;

use nexdb_core::query::{AccessPath, AggFunc, Order, Query, ResultSet};
use nexdb_core::{Batch, Column, DataType, Error, Result, Row, RowId, Value};

use crate::kernels::{Layout, Sums, accumulate, group, select};
use crate::plan::{Plan, Scan, plan};
use crate::reader::Reader;

/// How a query was executed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trace {
    /// The path that answered.
    pub path: AccessPath,
    /// Whether automatic selection fell back to the row store after `NotCovered`.
    pub fallback: bool,
}

fn rows_to_batch(plan: &Plan, mut rows: Vec<(RowId, Row)>) -> Batch {
    // Sorted by RowId: scan_range returns key order, and float sums depend on row order.
    rows.sort_by_key(|(id, _)| *id);
    let mut columns: Vec<Column> = plan
        .needed
        .iter()
        .map(|c| Column::with_capacity(plan.def.columns[c.index()].data_type, rows.len()))
        .collect();
    let mut row_ids = Vec::with_capacity(rows.len());
    for (id, row) in &rows {
        row_ids.push(*id);
        for (col, c) in columns.iter_mut().zip(&plan.needed) {
            col.push(&row.values()[c.index()]);
        }
    }
    Batch { row_ids, columns }
}

/// Runs the plan's scan: rows of the needed columns in `RowId` order, overlay applied.
fn scan(reader: &impl Reader, plan: &Plan) -> Result<Batch> {
    let t = plan.table;
    Ok(match &plan.scan {
        Scan::RowPoint { key } => {
            rows_to_batch(plan, reader.get_by_pk(t, key)?.into_iter().collect())
        }
        Scan::RowRange { range } if range.is_empty() => rows_to_batch(plan, Vec::new()),
        Scan::RowRange { range } => rows_to_batch(plan, reader.scan_range(t, range)?),
        Scan::RowFull => rows_to_batch(plan, reader.scan(t)?),
        Scan::Index { index, value } if plan.forced => {
            reader.index_scan(index.id, value, &plan.needed)?
        }
        Scan::Index { index, value } => reader.try_index_scan(index.id, value, &plan.needed)?,
        Scan::Column {
            projection,
            pushdown,
        } if plan.forced => {
            reader.scan_projection_columns(projection.id, &plan.needed, pushdown.as_ref())?
        }
        Scan::Column {
            projection,
            pushdown,
        } => reader.try_scan_projection_columns(projection.id, &plan.needed, pushdown.as_ref())?,
    })
}

/// Aggregates the selected rows; groups in key order, one row without `GROUP BY`.
fn aggregate(plan: &Plan, batch: &Batch, rows: &[usize]) -> Result<Vec<Vec<Value>>> {
    let q = &plan.query;
    let layout = Layout(&plan.needed);
    let (keys, group_of) = if q.group_by.is_empty() {
        (vec![Vec::new()], vec![0; rows.len()])
    } else {
        let columns: Vec<&Column> = q
            .group_by
            .iter()
            .map(|c| layout.column(batch, *c))
            .collect();
        group(&columns, rows)
    };
    let mut counts = vec![0usize; keys.len()];
    for g in &group_of {
        counts[*g as usize] += 1;
    }
    // Per-group row lists only for MIN/MAX.
    let members: Vec<Vec<usize>> = if q
        .aggs
        .iter()
        .any(|a| matches!(a.func, AggFunc::Min | AggFunc::Max))
    {
        let mut m = vec![Vec::new(); keys.len()];
        for (&r, &g) in rows.iter().zip(&group_of) {
            m[g as usize].push(r);
        }
        m
    } else {
        Vec::new()
    };
    // Per aggregate, typed sums over all groups in one pass; MIN/MAX through values.
    let mut columns: Vec<Vec<Value>> = Vec::with_capacity(q.aggs.len());
    for agg in &q.aggs {
        let mut out = Vec::with_capacity(keys.len());
        match (agg.func, agg.column) {
            (AggFunc::Count, None) => {
                for n in &counts {
                    out.push(Value::Int64(i64::try_from(*n).expect("fits")));
                }
            }
            (AggFunc::Min | AggFunc::Max, Some(c)) => {
                let col = layout.column(batch, c);
                for g in &members {
                    let values = g.iter().map(|&r| col.get(r)).filter(|v| *v != Value::Null);
                    let v = if agg.func == AggFunc::Min {
                        values.min()
                    } else {
                        values.max()
                    };
                    out.push(v.unwrap_or(Value::Null));
                }
            }
            (func, Some(c)) => {
                let mut sums = vec![Sums::default(); keys.len()];
                accumulate(layout.column(batch, c), rows, &group_of, &mut sums);
                for s in &sums {
                    out.push(match func {
                        AggFunc::Count => Value::Int64(s.non_null),
                        _ if s.non_null == 0 => Value::Null,
                        AggFunc::Sum if agg.input == DataType::Int64 => {
                            Value::Int64(i64::try_from(s.int).map_err(|_| Error::NumericOverflow)?)
                        }
                        AggFunc::Sum => Value::float(s.float),
                        #[allow(clippy::cast_precision_loss)] // ADR 0010: one rounding each
                        AggFunc::Avg if agg.input == DataType::Int64 => {
                            Value::float(s.int as f64 / s.non_null as f64)
                        }
                        #[allow(clippy::cast_precision_loss)]
                        AggFunc::Avg => Value::float(s.float / s.non_null as f64),
                        AggFunc::Min | AggFunc::Max => unreachable!("handled above"),
                    });
                }
            }
            (_, None) => unreachable!("only COUNT(*) has no column"),
        }
        columns.push(out);
    }
    let mut out: Vec<Vec<Value>> = keys
        .into_iter()
        .enumerate()
        .map(|(g, mut row)| {
            row.extend(columns.iter().map(|c| c[g].clone()));
            row
        })
        .collect();
    out.sort_by(|a, b| a[..q.group_by.len()].cmp(&b[..q.group_by.len()]));
    Ok(out)
}

fn compare(a: &[Value], b: &[Value], keys: &[(usize, Order)]) -> Ordering {
    for (i, order) in keys {
        let o = a[*i].cmp(&b[*i]);
        let o = if *order == Order::Desc {
            o.reverse()
        } else {
            o
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Runs a plan to a result set.
pub fn run(reader: &impl Reader, plan: &Plan) -> Result<ResultSet> {
    let batch = scan(reader, plan)?;
    let layout = Layout(&plan.needed);
    let q = &plan.query;
    let rows = select(plan.residual.as_ref(), &batch, &layout);
    let mut out = if q.is_aggregate() {
        aggregate(plan, &batch, &rows)?
    } else {
        let columns: Vec<_> = q.select.iter().map(|c| layout.column(&batch, *c)).collect();
        rows.iter()
            .map(|&r| columns.iter().map(|c| c.get(r)).collect())
            .collect()
    };
    // Stable: ties keep RowId (selection order) or group-key order.
    out.sort_by(|a, b| compare(a, b, &q.order_by));
    if let Some(n) = q.limit {
        out.truncate(n);
    }
    Ok(ResultSet::from_rows(q.output.clone(), out))
}

/// Plans and runs a query; automatic selection falls back to the row store on `NotCovered`.
pub fn execute_traced(reader: &impl Reader, query: &Query) -> Result<(ResultSet, Trace)> {
    let plan = plan(reader, query)?;
    let path = plan.scan.path();
    match run(reader, &plan) {
        Err(Error::NotCovered { .. }) if !plan.forced && path != AccessPath::Row => {
            let result = run(reader, &plan.on_rows())?;
            Ok((
                result,
                Trace {
                    path: AccessPath::Row,
                    fallback: true,
                },
            ))
        }
        other => other.map(|r| {
            (
                r,
                Trace {
                    path,
                    fallback: false,
                },
            )
        }),
    }
}

/// Plans and runs a query. Invariant 1: every access path returns the same logical result
/// (`ResultSet` equality, ADR 0021: batch boundaries and text's physical form do not count).
pub fn execute(reader: &impl Reader, query: &Query) -> Result<ResultSet> {
    execute_traced(reader, query).map(|(r, _)| r)
}
