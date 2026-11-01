//! Execution (Phase 6 spec, "Scans", "Operators"): scan to a `Batch` in `RowId` order, filter
//! to a selection vector, aggregate or project, sort, limit.

use std::cmp::Ordering;
use std::collections::HashMap;

use nexdb_core::query::{AccessPath, AggFunc, Order, Query, ResultSet};
use nexdb_core::{Batch, DataType, Error, Result, Row, RowId, Value};

use crate::kernels::{Layout, Sums, accumulate, select};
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
    rows.sort_by_key(|(id, _)| *id);
    let types: Vec<DataType> = plan
        .needed
        .iter()
        .map(|c| plan.def.columns[c.index()].data_type)
        .collect();
    let rows = rows
        .into_iter()
        .map(|(id, row)| {
            let values = plan
                .needed
                .iter()
                .map(|c| row.values()[c.index()].clone())
                .collect();
            (id, values)
        })
        .collect();
    Batch::from_rows(&types, rows)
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
        Scan::Index { index, value } => rows_to_batch(plan, reader.index_lookup(index.id, value)?),
        Scan::Column {
            projection,
            pushdown,
        } => {
            let batch = reader.scan_projection(projection.id, pushdown.as_ref())?;
            let columns = plan
                .needed
                .iter()
                .map(|c| {
                    let i = projection
                        .columns
                        .iter()
                        .position(|x| x == c)
                        .expect("projection contains every needed column");
                    batch.columns[i].clone()
                })
                .collect();
            Batch {
                row_ids: batch.row_ids,
                columns,
            }
        }
    })
}

#[derive(Clone, Debug)]
struct Group {
    key: Vec<Value>,
    rows: Vec<usize>,
}

/// Aggregates the selected rows; groups in key order, one row without `GROUP BY`.
fn aggregate(plan: &Plan, batch: &Batch, rows: &[usize]) -> Result<Vec<Vec<Value>>> {
    let q = &plan.query;
    let layout = Layout(&plan.needed);
    let mut index: HashMap<Vec<Value>, usize> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    if q.group_by.is_empty() {
        groups.push(Group {
            key: Vec::new(),
            rows: Vec::new(),
        });
    }
    let mut group_of = Vec::with_capacity(rows.len());
    for &r in rows {
        let g = if q.group_by.is_empty() {
            0
        } else {
            let key: Vec<Value> = q
                .group_by
                .iter()
                .map(|c| layout.column(batch, *c).get(r))
                .collect();
            match index.get(&key) {
                Some(g) => *g,
                None => {
                    index.insert(key.clone(), groups.len());
                    groups.push(Group {
                        key,
                        rows: Vec::new(),
                    });
                    groups.len() - 1
                }
            }
        };
        groups[g].rows.push(r);
        group_of.push(g);
    }
    // Per aggregate, typed sums over all groups in one pass; MIN/MAX through values.
    let mut columns: Vec<Vec<Value>> = Vec::with_capacity(q.aggs.len());
    for agg in &q.aggs {
        let mut out = Vec::with_capacity(groups.len());
        match (agg.func, agg.column) {
            (AggFunc::Count, None) => {
                for g in &groups {
                    out.push(Value::Int64(i64::try_from(g.rows.len()).expect("fits")));
                }
            }
            (AggFunc::Min | AggFunc::Max, Some(c)) => {
                let col = layout.column(batch, c);
                for g in &groups {
                    let values = g
                        .rows
                        .iter()
                        .map(|&r| col.get(r))
                        .filter(|v| *v != Value::Null);
                    let v = if agg.func == AggFunc::Min {
                        values.min()
                    } else {
                        values.max()
                    };
                    out.push(v.unwrap_or(Value::Null));
                }
            }
            (func, Some(c)) => {
                let mut sums = vec![Sums::default(); groups.len()];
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
    let mut out: Vec<Vec<Value>> = groups
        .into_iter()
        .enumerate()
        .map(|(g, group)| {
            let mut row = group.key;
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
    let rows = select(q.filter.as_ref(), &batch, &layout);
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
    Ok(ResultSet {
        columns: q.output.clone(),
        rows: out,
    })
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

/// Plans and runs a query.
pub fn execute(reader: &impl Reader, query: &Query) -> Result<ResultSet> {
    execute_traced(reader, query).map(|(r, _)| r)
}
