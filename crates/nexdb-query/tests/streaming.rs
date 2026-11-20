//! Phase 21 exit 6 counting tests: the executor consumes a streamed scan batch by batch. A
//! synthetic reader generates the batches and counts, at every pull, how many batches the
//! consumer still holds: every row of every batch shares one `Arc<str>` sentinel in a text
//! column, so its strong count is the number of rows alive. An aggregate over 100 000 rows
//! holds no earlier batch when it pulls the next (at most one batch at a time); a `LIMIT 10`
//! without `ORDER BY` stops pulling once it has 10 rows. The text column's values are clones
//! of the sentinel (`Value::Text` shares its `Arc`).

#![allow(clippy::unwrap_used)]

use std::cell::Cell;
use std::sync::Arc;

use nexdb_core::query::{AccessPath, Query, col, count, count_star, lit, sum};
use nexdb_core::{
    Batch, Column, ColumnDef, ColumnId, ColumnVec, DataType, Error, IndexDef, IndexId, KeyRange,
    ProjectionDef, ProjectionId, Result, Row, RowId, TableDef, TableId, Value, ValueRange,
};
use nexdb_query::{Batches, Reader, execute_traced};

struct Synthetic {
    def: TableDef,
    rows: usize,
    batch: usize,
    sentinel: Arc<str>,
    /// Batches generated.
    pulled: Cell<usize>,
    /// The most sentinel references alive (beyond the reader's own) at a pull.
    held_at_pull: Cell<usize>,
}

impl Synthetic {
    fn new(rows: usize, batch: usize) -> Self {
        let c = |name: &str, data_type| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable: true,
        };
        Self {
            def: TableDef {
                id: TableId::ZERO,
                name: "t".to_owned(),
                columns: vec![
                    c("cat", DataType::Int64),
                    c("name", DataType::Text),
                    c("v", DataType::Int64),
                ],
                primary_key: vec![ColumnId::ZERO],
                storage: Default::default(),
                evolution: Default::default(),
            },
            rows,
            batch,
            sentinel: Arc::from("sentinel"),
            pulled: Cell::new(0),
            held_at_pull: Cell::new(0),
        }
    }

    /// Rows `from..to` passing `filter`: `cat = i % 10`, `name` the sentinel, `v = i`.
    fn batch_of(
        &self,
        from: usize,
        to: usize,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Batch {
        let value = |c: usize, i: usize| match c {
            0 => Value::Int64(i64::try_from(i % 10).unwrap()),
            1 => Value::Text(self.sentinel.clone()),
            _ => Value::Int64(i64::try_from(i).unwrap()),
        };
        let rows: Vec<usize> = (from..to)
            .filter(|i| filter.is_none_or(|f| f.matches(&value(f.column.index(), *i))))
            .collect();
        let n = rows.len();
        let ints = |f: &dyn Fn(usize) -> i64| {
            Column::new(
                ColumnVec::Int64(rows.iter().map(|i| f(*i)).collect()),
                vec![true; n],
            )
        };
        Batch {
            row_ids: rows.iter().map(|i| RowId::new(*i as u64)).collect(),
            columns: columns
                .iter()
                .map(|c| match c.index() {
                    0 => ints(&|i| i64::try_from(i % 10).unwrap()),
                    1 => Column::new(
                        ColumnVec::Text(vec![self.sentinel.clone(); n]),
                        vec![true; n],
                    ),
                    _ => ints(&|i| i64::try_from(i).unwrap()),
                })
                .collect(),
        }
    }

    fn stream<'r>(&'r self, columns: Vec<ColumnId>, filter: Option<&'r ValueRange>) -> Batches<'r> {
        let mut next = 0;
        Box::new(std::iter::from_fn(move || {
            if next >= self.rows {
                return None;
            }
            let held = Arc::strong_count(&self.sentinel) - 1;
            self.held_at_pull.set(self.held_at_pull.get().max(held));
            self.pulled.set(self.pulled.get() + 1);
            let to = (next + self.batch).min(self.rows);
            let b = self.batch_of(next, to, &columns, filter);
            next = to;
            Some(Ok(b))
        }))
    }
}

fn unsupported<T>() -> Result<T> {
    Err(Error::Unsupported {
        message: "not a path of the synthetic reader".to_owned(),
    })
}

impl Reader for Synthetic {
    fn table_id(&self, _name: &str) -> Result<TableId> {
        Ok(TableId::ZERO)
    }
    fn table_def(&self, _t: TableId) -> Result<TableDef> {
        Ok(self.def.clone())
    }
    fn projections_of(&self, _t: TableId) -> Vec<ProjectionDef> {
        Vec::new()
    }
    fn indexes_of(&self, _t: TableId) -> Vec<IndexDef> {
        Vec::new()
    }
    fn scan(&self, _t: TableId) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn get_by_pk(&self, _t: TableId, _key: &[Value]) -> Result<Option<(RowId, Row)>> {
        unsupported()
    }
    fn scan_range(&self, _t: TableId, _range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn scan_projection(&self, _p: ProjectionId, _f: Option<&ValueRange>) -> Result<Batch> {
        unsupported()
    }
    fn scan_projection_columns(
        &self,
        _p: ProjectionId,
        _columns: &[ColumnId],
        _f: Option<&ValueRange>,
    ) -> Result<Batch> {
        unsupported()
    }
    fn index_lookup(&self, _i: IndexId, _value: &Value) -> Result<Vec<(RowId, Row)>> {
        unsupported()
    }
    fn index_scan(&self, _i: IndexId, _value: &Value, _columns: &[ColumnId]) -> Result<Batch> {
        unsupported()
    }
    fn scan_table_columns(
        &self,
        _t: TableId,
        _columns: &[ColumnId],
        _f: Option<&ValueRange>,
    ) -> Result<Batch> {
        unsupported()
    }
    fn table_columns<'r>(
        &'r self,
        _t: TableId,
        columns: &'r [ColumnId],
        filter: Option<&'r ValueRange>,
    ) -> Result<Batches<'r>> {
        Ok(self.stream(columns.to_vec(), filter))
    }
    fn rows<'r>(&'r self, _t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        Ok(self.stream(columns.to_vec(), None))
    }
}

#[test]
fn an_aggregate_over_100_000_rows_holds_one_batch_at_a_time() {
    for path in [AccessPath::TableColumns, AccessPath::Row] {
        let r = Synthetic::new(100_000, 1_000);
        let q = Query::table("t")
            .group_by(["cat"])
            .agg(count_star())
            .agg(count("name"))
            .agg(sum("v"))
            .force_access_path(path);
        let (result, trace) = execute_traced(&r, &q).unwrap();
        assert_eq!(r.pulled.get(), 100, "{path:?}");
        assert_eq!(trace.batches, 100);
        assert_eq!(
            r.held_at_pull.get(),
            0,
            "{path:?}: no earlier batch is alive when the next one is pulled"
        );
        let rows = result.to_rows();
        assert_eq!(rows.len(), 10);
        for (g, row) in rows.iter().enumerate() {
            let g = i64::try_from(g).unwrap();
            // cat g: v = g, g + 10, …; 10 000 rows.
            let total: i64 = (0..10_000).map(|k| g + 10 * k).sum();
            assert_eq!(
                row,
                &vec![
                    Value::Int64(g),
                    Value::Int64(10_000),
                    Value::Int64(10_000),
                    Value::Int64(total)
                ]
            );
        }
    }
}

#[test]
fn a_limit_without_order_by_stops_pulling() {
    // v ≥ 995 selects 5 rows of the first batch and every row of the second: LIMIT 10 needs two
    // batches of the 100.
    let r = Synthetic::new(100_000, 1_000);
    let q = Query::table("t")
        .select(["v"])
        .filter(col("v").ge(lit(995)))
        .limit(10)
        .force_access_path(AccessPath::TableColumns);
    let (result, trace) = execute_traced(&r, &q).unwrap();
    assert_eq!(r.pulled.get(), 2);
    assert_eq!(trace.batches, 2);
    let values: Vec<Value> = result
        .to_rows()
        .into_iter()
        .map(|mut v| v.remove(0))
        .collect();
    assert_eq!(values, (995..1_005).map(Value::Int64).collect::<Vec<_>>());
    // With ORDER BY everything is read.
    let r = Synthetic::new(100_000, 1_000);
    let q = Query::table("t")
        .select(["v"])
        .order_by("v", nexdb_core::query::Order::Desc)
        .limit(10)
        .force_access_path(AccessPath::TableColumns);
    let (result, _) = execute_traced(&r, &q).unwrap();
    assert_eq!(r.pulled.get(), 100);
    assert_eq!(result.to_rows()[0], vec![Value::Int64(99_999)]);
}

/// Phase 25 (items A0 and A9; spec "Executor", finding M12): `GROUP_KEY_VALUES` counts the
/// `Vec<Value>` group keys built. Today's executor built one per local group of each batch and
/// one per new global group (100 batches of 10 categories: 100 × 10 + 10); since A9 a typed
/// `Int64` key builds one per group (fails before), and every row goes through the kernel.
#[test]
fn group_key_values_counts_one_key_per_group() {
    let r = Synthetic::new(100_000, 1_000);
    let q = Query::table("t")
        .group_by(["cat"])
        .agg(sum("v"))
        .force_access_path(AccessPath::TableColumns);
    let before = nexdb_query::group_key_values();
    let rows = nexdb_query::kernel_rows();
    let (result, _) = execute_traced(&r, &q).unwrap();
    assert_eq!(result.to_rows().len(), 10);
    assert_eq!(nexdb_query::group_key_values() - before, 10);
    assert_eq!(nexdb_query::kernel_rows() - rows, 100_000);
}
