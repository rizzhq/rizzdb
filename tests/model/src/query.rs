//! The reference query evaluator: row at a time over a snapshot's rows, with the docs/internals/sql-and-types.md
//! semantics, written independently of the engine's batch operators. Its results are batches of
//! at most [`REFERENCE_BATCH_ROWS`] rows (docs/internals/query-execution.md). Also the result comparison with the float
//! tolerance.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use rizzdb_core::ast::{AggFunc, BoundAgg, BoundExpr, BoundQuery, Order, ResultSet};
use rizzdb_core::{Column, DataType, Error, ResultBatch, Row, RowId, Value};

/// A reference result: the result set and, per cell, the allowed absolute error (`0` = exact,
/// infinite = unchecked).
#[derive(Clone, Debug, PartialEq)]
pub struct Expected {
    /// The result.
    pub result: ResultSet,
    /// Tolerance per cell: one entry per logical row of `result`, one per output column.
    pub tolerance: Vec<Vec<f64>>,
}

/// Three-valued evaluation: `Bool` or `Null` for predicates, the value for columns/literals.
fn eval(e: &BoundExpr, row: &Row) -> Value {
    match e {
        BoundExpr::Column(c, _) => row.values()[c.index()].clone(),
        BoundExpr::Literal(v) => v.clone(),
        BoundExpr::Cmp(op, a, b) => match eval(a, row).sql_cmp(&eval(b, row)) {
            None => Value::Null,
            Some(ordering) => Value::Bool(op.holds(ordering)),
        },
        BoundExpr::And(a, b) => match (eval(a, row), eval(b, row)) {
            (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
            (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
            _ => Value::Null,
        },
        BoundExpr::Or(a, b) => match (eval(a, row), eval(b, row)) {
            (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
            (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
            _ => Value::Null,
        },
        BoundExpr::Not(a) => match eval(a, row) {
            Value::Bool(b) => Value::Bool(!b),
            _ => Value::Null,
        },
        BoundExpr::IsNull(a) => Value::Bool(eval(a, row) == Value::Null),
        // By the definition, not the engine's search: NULL, found, else NULL with a NULL in
        // the list.
        BoundExpr::InList(list) => match &row.values()[list.column().index()] {
            Value::Null => Value::Null,
            v if list.values().iter().any(|x| x == v) => Value::Bool(true),
            _ if list.has_null() => Value::Null,
            _ => Value::Bool(false),
        },
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => match (eval(expr, row), eval(pattern, row)) {
            (Value::Text(s), Value::Text(p)) => Value::Bool(like_dp(&s, &p) ^ *negated),
            _ => Value::Null,
        },
    }
}

/// Independent textbook DP SQL `LIKE` matcher (`%` = any sequence, `_` = any single char)
/// for differential verification against the engine's two-pointer matcher.
fn like_dp(text: &str, pattern: &str) -> bool {
    let s: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let mut dp = vec![false; s.len() + 1];
    dp[0] = true;
    for &pc in &p {
        let mut next = vec![false; s.len() + 1];
        if pc == '%' {
            let mut seen = false;
            for i in 0..=s.len() {
                seen |= dp[i];
                next[i] = seen;
            }
        } else {
            for i in 0..s.len() {
                if dp[i] && (pc == '_' || pc == s[i]) {
                    next[i + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[s.len()]
}

#[derive(Clone, Debug)]
struct Acc {
    rows: i64,
    non_null: i64,
    int_sum: i128,
    float_sum: f64,
    /// `Σ|x|` over finite inputs.
    abs_sum: f64,
    /// An infinite or NaN input was seen.
    special: bool,
    /// Every finite input was integral.
    integral: bool,
    min: Option<Value>,
    max: Option<Value>,
    /// The values added so far, for a `DISTINCT` aggregate.
    seen: std::collections::BTreeSet<Value>,
}

impl Acc {
    fn new() -> Self {
        Self {
            rows: 0,
            non_null: 0,
            int_sum: 0,
            float_sum: 0.0,
            abs_sum: 0.0,
            special: false,
            integral: true,
            min: None,
            max: None,
            seen: std::collections::BTreeSet::new(),
        }
    }

    /// Adds a row's value; with `distinct`, a value added before counts as a row only.
    fn add(&mut self, v: Option<&Value>, distinct: bool) {
        self.rows += 1;
        let Some(v) = v.filter(|v| **v != Value::Null) else {
            return;
        };
        if distinct && !self.seen.insert(v.clone()) {
            return;
        }
        self.non_null += 1;
        match v {
            Value::Int64(x) => self.int_sum += i128::from(*x),
            // Decimals sum their units exactly (docs/internals/sql-and-types.md).
            Value::Decimal(d) => self.int_sum += d.units(),
            Value::Float64(x) => {
                self.float_sum += x.get();
                if x.get().is_finite() {
                    self.abs_sum += x.get().abs();
                    self.integral &= x.get().fract() == 0.0;
                } else {
                    self.special = true;
                }
            }
            _ => {}
        }
        if self.min.as_ref().is_none_or(|m| v < m) {
            self.min = Some(v.clone());
        }
        if self.max.as_ref().is_none_or(|m| v > m) {
            self.max = Some(v.clone());
        }
    }

    /// The aggregate's value and tolerance.
    fn finish(&self, agg: &BoundAgg) -> Result<(Value, f64), Error> {
        // A finite part that can overflow makes any order's result legitimate (unchecked);
        // integral inputs below 2^53 and infinite/NaN outcomes are order-independent (exact);
        // otherwise use the docs/internals/sql-and-types.md relative bound.
        let tol = |abs: f64| {
            if abs > f64::MAX / 2.0 {
                f64::INFINITY
            } else if self.special || (self.integral && abs < 9_007_199_254_740_992.0) {
                0.0
            } else {
                1e-9 * abs + 1e-12
            }
        };
        let none = self.non_null == 0;
        // A distinct aggregate's sums hold each value once.
        Ok(match agg.func.plain().0 {
            AggFunc::Count if agg.column.is_none() => (Value::Int64(self.rows), 0.0),
            AggFunc::Count => (Value::Int64(self.non_null), 0.0),
            _ if none => (Value::Null, 0.0),
            AggFunc::Sum if agg.input == DataType::Int64 => (
                Value::Int64(i64::try_from(self.int_sum).map_err(|_| Error::NumericOverflow)?),
                0.0,
            ),
            AggFunc::Sum if matches!(agg.input, DataType::Decimal { .. }) => {
                (agg.input.sum_finish(self.int_sum)?, 0.0)
            }
            AggFunc::Sum => (Value::float(self.float_sum), tol(self.abs_sum)),
            AggFunc::Avg if matches!(agg.input, DataType::Decimal { .. }) => {
                unreachable!("Decimal AVG is harmonized column-wise in evaluate()")
            }
            AggFunc::Avg if agg.input == DataType::Int64 => {
                // Exact sum, one rounding: i128 → f64 then divide.
                #[allow(clippy::cast_precision_loss)]
                let avg = self.int_sum as f64 / self.non_null as f64;
                (Value::float(avg), 0.0)
            }
            AggFunc::Avg => {
                #[allow(clippy::cast_precision_loss)]
                let n = self.non_null as f64;
                let t = tol(self.abs_sum);
                // An exact sum divided once is exact across paths too.
                (
                    Value::float(self.float_sum / n),
                    if t == 0.0 { 0.0 } else { t / n },
                )
            }
            AggFunc::Min => (self.min.clone().unwrap_or(Value::Null), 0.0),
            AggFunc::Max => (self.max.clone().unwrap_or(Value::Null), 0.0),
            _ => unreachable!("DISTINCT is taken off"),
        })
    }
}

/// Compares two output rows by the sort keys.
fn compare(a: &[Value], b: &[Value], keys: &[(usize, Order)]) -> Ordering {
    for (i, order) in keys {
        let o = order.cmp_values(&a[*i], &b[*i]);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Evaluates a bound query over the rows visible to the transaction, in `RowId` order.
pub fn evaluate(q: &BoundQuery, mut rows: Vec<(RowId, Row)>) -> Result<Expected, Error> {
    rows.sort_by_key(|(id, _)| *id);
    let kept = rows
        .into_iter()
        .filter(|(_, row)| {
            q.filter
                .as_ref()
                .is_none_or(|f| eval(f, row) == Value::Bool(true))
        })
        .map(|(_, row)| row);
    let mut harmonized_types: Vec<Option<DataType>> = vec![None; q.output.len()];
    let mut out: Vec<(Vec<Value>, Vec<f64>)> = if q.is_aggregate() {
        let mut groups: BTreeMap<Vec<Value>, Vec<Acc>> = BTreeMap::new();
        if q.group_by.is_empty() {
            groups.insert(Vec::new(), vec![Acc::new(); q.aggs.len()]);
        }
        for row in kept {
            let key = q
                .group_by
                .iter()
                .map(|c| row.values()[c.index()].clone())
                .collect();
            let accs = groups
                .entry(key)
                .or_insert_with(|| vec![Acc::new(); q.aggs.len()]);
            for (acc, agg) in accs.iter_mut().zip(&q.aggs) {
                acc.add(
                    agg.column.map(|c| &row.values()[c.index()]),
                    agg.func.plain().1,
                );
            }
        }
        let entries: Vec<(Vec<Value>, Vec<Acc>)> = groups.into_iter().collect();
        let mut decimal_avgs: Vec<Option<Column>> = Vec::with_capacity(q.aggs.len());
        for (a, agg) in q.aggs.iter().enumerate() {
            if agg.func.plain().0 == AggFunc::Avg && matches!(agg.input, DataType::Decimal { .. }) {
                let col = agg
                    .input
                    .avg_finish_column_i192(entries.iter().map(|(_, accs)| {
                        let acc = &accs[a];
                        let valid = acc.non_null > 0;
                        let count = acc.non_null.max(1).unsigned_abs();
                        let lo = acc.int_sum.cast_unsigned();
                        let hi = if acc.int_sum < 0 { -1 } else { 0 };
                        (lo, hi, count, valid)
                    }))?;
                harmonized_types[q.group_by.len() + a] = Some(col.data_type());
                decimal_avgs.push(Some(col));
            } else {
                decimal_avgs.push(None);
            }
        }
        let mut out = Vec::with_capacity(entries.len());
        for (gi, (key, accs)) in entries.into_iter().enumerate() {
            let mut tolerance = vec![0.0; key.len()];
            let mut values = key;
            for (a, (acc, agg)) in accs.iter().zip(&q.aggs).enumerate() {
                let (v, t) = if let Some(col) = &decimal_avgs[a] {
                    (col.get(gi), 0.0)
                } else {
                    acc.finish(agg)?
                };
                values.push(v);
                tolerance.push(t);
            }
            out.push((values, tolerance));
        }
        out
    } else {
        kept.map(|row| {
            let values: Vec<Value> = q
                .select
                .iter()
                .map(|c| row.values()[c.index()].clone())
                .collect();
            let n = values.len();
            (values, vec![0.0; n])
        })
        .collect()
    };
    // Stable: ties keep RowId or group-key order.
    out.sort_by(|a, b| compare(&a.0, &b.0, &q.order_by));
    if let Some(n) = q.limit {
        out.truncate(n);
    }
    let (rows, tolerance): (Vec<Vec<Value>>, _) = out.into_iter().unzip();
    let mut out_columns = q.output.clone();
    if !rows.is_empty() {
        for ((_, dt), h) in out_columns.iter_mut().zip(harmonized_types) {
            if let Some(h_dt) = h {
                *dt = h_dt;
            }
        }
    }
    Ok(Expected {
        result: batched(&out_columns, &rows),
        tolerance,
    })
}

/// Rows per batch of a reference result. The engine emits one batch per non-empty result, so
/// every differential comparison crosses batch boundaries and physical text forms on the
/// expected side.
pub const REFERENCE_BATCH_ROWS: usize = 3;

/// The rows as consecutive batches of at most [`REFERENCE_BATCH_ROWS`] rows, plain `Text`.
fn batched(columns: &[(String, DataType)], rows: &[Vec<Value>]) -> ResultSet {
    let batches = rows
        .chunks(REFERENCE_BATCH_ROWS)
        .map(|chunk| {
            let mut out: Vec<Column> = columns.iter().map(|(_, t)| Column::empty(*t)).collect();
            for row in chunk {
                assert_eq!(row.len(), out.len(), "one value per output column");
                for (col, v) in out.iter_mut().zip(row) {
                    col.push(v);
                }
            }
            ResultBatch::new(out)
        })
        .collect();
    ResultSet::new(columns.to_vec(), batches)
}

/// Whether `actual` matches the reference: same columns and row count; cells equal, or within
/// the tolerance for floats (`0` = exact, infinite = any float). Walks both row views in
/// lockstep and checks that both end together.
pub fn matches(expected: &Expected, actual: &ResultSet) -> Result<(), String> {
    let e = &expected.result;
    if e.columns() != actual.columns() || e.row_count() != actual.row_count() {
        return Err(format!(
            "shape: expected {} rows of {:?}, got {} rows of {:?}",
            e.row_count(),
            e.columns(),
            actual.row_count(),
            actual.columns()
        ));
    }
    let width = e.columns().len();
    let (mut expected_rows, mut actual_rows) = (e.rows(), actual.rows());
    let mut r = 0;
    loop {
        let (er, ar) = match (expected_rows.next(), actual_rows.next()) {
            (None, None) => break,
            (Some(er), Some(ar)) => (er, ar),
            (er, _) => {
                return Err(format!(
                    "row iterators end apart: the {} side ended after {r} rows",
                    if er.is_none() { "expected" } else { "actual" }
                ));
            }
        };
        for (c, &tol) in expected.tolerance[r].iter().enumerate().take(width) {
            let (ev, av) = (er.get(c), ar.get(c));
            let ok = match (&ev, &av) {
                _ if tol == 0.0 => ev == av,
                (Value::Float64(_), Value::Float64(_)) if tol.is_infinite() => true,
                (Value::Float64(x), Value::Float64(y)) => {
                    x.get().is_finite() && (x.get() - y.get()).abs() <= tol
                }
                _ => ev == av,
            };
            if !ok {
                return Err(format!(
                    "row {r} column {c}: expected {ev:?} (±{tol}), got {av:?}"
                ));
            }
        }
        r += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::ast::{Query, avg, col, count, count_star, lit, max, min, sum};
    use rizzdb_core::{ColumnDef, ColumnId, TableDef, TableId};

    fn table() -> TableDef {
        let c = |name: &str, data_type, nullable| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable,
        };
        TableDef {
            id: TableId::ZERO,
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: vec![
                c("id", DataType::Int64, false),
                c("cat", DataType::Text, true),
                c("f", DataType::Float64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: None,
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    fn rows(data: &[(i64, Option<&str>, Option<f64>)]) -> Vec<(RowId, Row)> {
        data.iter()
            .enumerate()
            .map(|(i, (id, cat, f))| {
                (
                    RowId::new(i as u64),
                    Row::new(vec![
                        Value::Int64(*id),
                        cat.map_or(Value::Null, Value::text),
                        f.map_or(Value::Null, Value::float),
                    ]),
                )
            })
            .collect()
    }

    fn run(q: Query, data: &[(i64, Option<&str>, Option<f64>)]) -> Result<Vec<Vec<Value>>, Error> {
        evaluate(&q.bind(&table()).unwrap(), rows(data)).map(|e| e.result.to_rows())
    }

    const DATA: &[(i64, Option<&str>, Option<f64>)] = &[
        (1, Some("a"), Some(1.0)),
        (2, None, None),
        (3, Some("a"), Some(f64::NAN)),
        (4, Some("b"), Some(-0.0)),
        (5, None, Some(2.0)),
    ];

    #[test]
    fn three_valued_filters() {
        let ids = |q: Query| -> Vec<Value> {
            run(q.select(["id"]), DATA)
                .unwrap()
                .into_iter()
                .map(|r| r[0].clone())
                .collect()
        };
        let t = Query::table("t");
        // NULL never matches a comparison, also under NOT.
        assert_eq!(ids(t.clone().filter(col("cat").eq(lit("a")))).len(), 2);
        assert_eq!(ids(t.clone().filter(!col("cat").eq(lit("a")))).len(), 1);
        assert_eq!(ids(t.clone().filter(col("cat").is_null())).len(), 2);
        // NULL OR TRUE is TRUE; NULL AND TRUE is NULL.
        let or = col("cat").eq(lit("a")).or(col("id").eq(lit(2)));
        assert_eq!(ids(t.clone().filter(or)).len(), 3);
        // NaN sorts after every number; -0.0 equals 0.0.
        assert_eq!(
            ids(t.clone().filter(col("f").gt(lit(1e300)))),
            vec![Value::Int64(3)]
        );
        assert_eq!(
            ids(t.clone().filter(col("f").eq(lit(0.0)))),
            vec![Value::Int64(4)]
        );
        assert_eq!(ids(t.filter(lit(Value::Null).eq(col("id")))).len(), 0);
    }

    #[test]
    fn aggregates_and_groups() {
        let q = Query::table("t")
            .group_by(["cat"])
            .agg(count_star())
            .agg(count("f"))
            .agg(min("f"))
            .agg(max("f"))
            .agg(sum("id"));
        assert_eq!(
            run(q, DATA).unwrap(),
            vec![
                // The NULL group sorts first.
                vec![
                    Value::Null,
                    Value::Int64(2),
                    Value::Int64(1),
                    Value::float(2.0),
                    Value::float(2.0),
                    Value::Int64(7)
                ],
                vec![
                    Value::text("a"),
                    Value::Int64(2),
                    Value::Int64(2),
                    Value::float(1.0),
                    Value::float(f64::NAN),
                    Value::Int64(4)
                ],
                vec![
                    Value::text("b"),
                    Value::Int64(1),
                    Value::Int64(1),
                    Value::float(0.0),
                    Value::float(0.0),
                    Value::Int64(4)
                ],
            ]
        );
        // No GROUP BY: one row, also over no input; SUM/AVG/MIN of nothing are NULL.
        let q = Query::table("t")
            .filter(col("id").gt(lit(99)))
            .agg(count_star())
            .agg(sum("f"))
            .agg(avg("id"))
            .agg(min("cat"));
        assert_eq!(
            run(q, DATA).unwrap(),
            vec![vec![Value::Int64(0), Value::Null, Value::Null, Value::Null]]
        );
        // GROUP BY over no input: no rows.
        let q = Query::table("t")
            .filter(col("id").gt(lit(99)))
            .group_by(["cat"])
            .agg(count_star());
        assert!(run(q, DATA).unwrap().is_empty());
    }

    #[test]
    fn int_sum_overflow_and_exact_avg() {
        let big = &[(i64::MAX, None, None), (1, None, None)];
        assert_eq!(
            run(Query::table("t").agg(sum("id")), big),
            Err(Error::NumericOverflow)
        );
        // AVG from the exact i128 sum: (MAX + 1) / 2 without overflow.
        assert_eq!(
            run(Query::table("t").agg(avg("id")), big).unwrap(),
            vec![vec![Value::float((i64::MAX as f64 + 1.0) / 2.0)]]
        );
    }

    #[test]
    fn order_and_limit() {
        let q = Query::table("t")
            .select(["id", "cat"])
            .order_by("cat", Order::Desc)
            .limit(3);
        // Desc reverses the total order (NULL last); ties keep RowId order.
        assert_eq!(
            run(q, DATA)
                .unwrap()
                .into_iter()
                .map(|r| r[0].clone())
                .collect::<Vec<_>>(),
            vec![Value::Int64(4), Value::Int64(1), Value::Int64(3)]
        );
    }

    /// Hand-computed output shapes, so a `Query::bind` bug shared with the engine shows up.
    #[test]
    fn output_shapes_by_hand() {
        // Default select is every column, in table order.
        let e = evaluate(&Query::table("t").bind(&table()).unwrap(), rows(DATA)).unwrap();
        let names: Vec<_> = e.result.columns().iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["id", "cat", "f"]);
        assert_eq!(
            e.result.to_rows()[1],
            vec![Value::Int64(2), Value::Null, Value::Null]
        );
        // ORDER BY an aggregate output, then a group column descending.
        let q = Query::table("t")
            .group_by(["cat"])
            .agg(count_star())
            .agg(max("id"))
            .order_by("count(*)", Order::Asc)
            .order_by("cat", Order::Desc);
        let rows = run(q, DATA).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Value::text("b"), Value::Int64(1), Value::Int64(4)],
                vec![Value::text("a"), Value::Int64(2), Value::Int64(3)],
                vec![Value::Null, Value::Int64(2), Value::Int64(5)],
            ]
        );
        let e = evaluate(
            &Query::table("t")
                .group_by(["cat"])
                .agg(avg("id"))
                .bind(&table())
                .unwrap(),
            rows_of(DATA),
        )
        .unwrap();
        assert_eq!(
            e.result.columns(),
            vec![
                ("cat".to_owned(), DataType::Text),
                ("avg(id)".to_owned(), DataType::Float64)
            ]
        );
        assert_eq!(e.result.to_rows()[0][1], Value::float(3.5));
    }

    fn rows_of(data: &[(i64, Option<&str>, Option<f64>)]) -> Vec<(RowId, Row)> {
        rows(data)
    }

    #[test]
    fn float_tolerance() {
        let q = Query::table("t").agg(sum("f")).agg(avg("f"));
        // Integral inputs: exact.
        let data = &[(1, None, Some(3.0)), (2, None, Some(-1.0))];
        let e = evaluate(&q.bind(&table()).unwrap(), rows(data)).unwrap();
        assert_eq!(e.tolerance, vec![vec![0.0, 0.0]]);
        // Huge inputs: unchecked.
        let data = &[(1, None, Some(f64::MAX)), (2, None, Some(-f64::MAX))];
        let e = evaluate(&q.bind(&table()).unwrap(), rows(data)).unwrap();
        assert!(e.tolerance[0][0].is_infinite());
        let data = &[
            (1, None, Some(0.1)),
            (2, None, Some(0.2)),
            (3, None, Some(0.3)),
        ];
        let e = evaluate(&q.bind(&table()).unwrap(), rows(data)).unwrap();
        assert!(matches(&e, &with_cell(&e.result, 0, 0, Value::float(0.6 + 1e-12))).is_ok());
        assert!(matches(&e, &with_cell(&e.result, 0, 0, Value::float(0.61))).is_err());
        // A non-finite expected sum must match exactly.
        let data = &[(1, None, Some(f64::INFINITY)), (2, None, Some(1.0))];
        let e = evaluate(&q.bind(&table()).unwrap(), rows(data)).unwrap();
        assert!(matches(&e, &e.result.clone()).is_ok());
        assert!(matches(&e, &with_cell(&e.result, 0, 0, Value::float(1e308))).is_err());
    }

    /// `result` with cell (`r`, `c`) replaced, as one batch.
    fn with_cell(result: &ResultSet, r: usize, c: usize, v: Value) -> ResultSet {
        let mut rows = result.to_rows();
        rows[r][c] = v;
        ResultSet::from_rows(result.columns().to_vec(), rows)
    }

    /// D2: a 7-row reference result is batched 3, 3, 1 and matches the same rows as one
    /// engine-shaped batch (text as `Dict` with an extra); one changed cell in the last batch
    /// fails.
    #[test]
    fn reference_batches_cross_boundaries() {
        let data: Vec<(i64, Option<&str>, Option<f64>)> = (0..7)
            .map(|i| {
                let cat = [Some("a"), None, Some("b"), Some("x")][i % 4];
                (i as i64, cat, Some(i as f64 / 4.0))
            })
            .collect();
        let e = evaluate(&Query::table("t").bind(&table()).unwrap(), rows(&data)).unwrap();
        let lengths: Vec<usize> = e.result.batches().iter().map(|b| b.len()).collect();
        assert_eq!(lengths, [3, 3, 1]);
        assert!(e.result.batches().iter().all(|b| {
            b.columns()
                .iter()
                .all(|c| !matches!(c.data(), rizzdb_core::ColumnVec::Dict(_)))
        }));
        let engine = |last_id: i64| {
            let dict: std::sync::Arc<[std::sync::Arc<str>]> =
                ["a", "b"].into_iter().map(std::sync::Arc::from).collect();
            let mut cat = Column::new(
                rizzdb_core::ColumnVec::Dict(rizzdb_core::Dict::new(dict)),
                Vec::new(),
            );
            let (mut id, mut f) = (
                Column::empty(DataType::Int64),
                Column::empty(DataType::Float64),
            );
            for (i, (k, c, x)) in data.iter().enumerate() {
                id.push(&Value::Int64(if i == 6 { last_id } else { *k }));
                cat.push(&c.map_or(Value::Null, Value::text));
                f.push(&x.map_or(Value::Null, Value::float));
            }
            ResultSet::new(
                e.result.columns().to_vec(),
                vec![ResultBatch::new(vec![id, cat, f])],
            )
        };
        let same = engine(6);
        assert_eq!(same.batches().len(), 1);
        assert_eq!(matches(&e, &same), Ok(()));
        assert_eq!(e.result, same, "logical equality agrees");
        let changed = engine(60);
        let err = matches(&e, &changed).unwrap_err();
        assert!(err.contains("row 6 column 0"), "{err}");
        assert_ne!(e.result, changed);
    }
}
