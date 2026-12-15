//! Both models, and the push pipelines on several threads, return the same groups.

use std::sync::Arc;

use rizzdb_core::{Column, DataType, Value};
use rizzdb_pipeline_proto::Chunk;
use rizzdb_pipeline_proto::kernels::{Agg, AggSpec, GroupKey, Pred};
use rizzdb_pipeline_proto::queries::{JoinSpec, QuerySpec, run_pull, run_push, run_push_parallel};
use rizzdb_pipeline_proto::source::MemSource;

fn chunk(types: &[DataType], rows: &[Vec<Value>]) -> Chunk {
    let mut cols: Vec<Column> = types.iter().map(|t| Column::empty(*t)).collect();
    for row in rows {
        for (c, v) in cols.iter_mut().zip(row) {
            c.push(v);
        }
    }
    Chunk::new(cols, rows.len())
}

/// `facts(amount, dim_id)` in chunks of 100 rows and `dims(id, region, weight)`.
fn tables() -> (Vec<Chunk>, Vec<Chunk>) {
    let facts = (0..10)
        .map(|c| {
            let rows: Vec<Vec<Value>> = (0..100)
                .map(|i| {
                    let n = c * 100 + i;
                    vec![Value::Int64(n), Value::Int64(n % 7)]
                })
                .collect();
            chunk(&[DataType::Int64, DataType::Int64], &rows)
        })
        .collect();
    let dims: Vec<Vec<Value>> = (0..6)
        .map(|i| {
            vec![
                Value::Int64(i),
                Value::Text(Arc::from(format!("region-{}", i % 2))),
                Value::Int64(i * 10),
            ]
        })
        .collect();
    let types = [DataType::Int64, DataType::Text, DataType::Int64];
    (facts, vec![chunk(&types, &dims)])
}

#[test]
fn a_filtered_join_with_groups_agrees_in_every_model() {
    let (facts, dims) = tables();
    let q = QuerySpec {
        name: "test",
        sql: String::new(),
        fact_cols: vec!["amount", "dim_id"],
        filter: Some((Pred::LeI64(0, 499), vec![0, 1])),
        join: Some(JoinSpec {
            table: "dims",
            cols: vec!["id", "region", "weight"],
            filter: Some((Pred::GeI64(2, 10), vec![0, 1])),
            build: (0, vec![1]),
            probe: (1, vec![0]),
        }),
        agg: AggSpec {
            key: Some((1, true)),
            aggs: vec![Agg::Count, Agg::Sum(0)],
        },
    };
    // Rows 0..=499 whose dim_id is 1..=5 (0 is filtered out of dims, 6 has no dimension).
    let mut want = [(0i128, 0i128); 2];
    for n in 0..500i128 {
        let dim = n % 7;
        if (1..=5).contains(&dim) {
            let region = (dim % 2) as usize;
            want[region].0 += 1;
            want[region].1 += n;
        }
    }
    let want: Vec<(GroupKey, Vec<i128>)> = want
        .iter()
        .enumerate()
        .map(|(r, (n, s))| {
            (
                GroupKey::Text(Arc::from(format!("region-{r}"))),
                vec![*n, *s],
            )
        })
        .collect();

    let (f, d) = (MemSource::new(&facts), MemSource::new(&dims));
    assert_eq!(
        run_pull(&q, Box::new(&f), Some(Box::new(&d))).unwrap(),
        want
    );
    let (f, d) = (MemSource::new(&facts), MemSource::new(&dims));
    assert_eq!(
        run_push(&q, Box::new(&f), Some(Box::new(&d))).unwrap(),
        want
    );
    for threads in [1, 3] {
        let (f, d) = (MemSource::new(&facts), MemSource::new(&dims));
        assert_eq!(run_push_parallel(&q, &f, Some(&d), threads), want);
    }
}

#[test]
fn an_aggregate_without_groups_over_no_rows_is_one_row_of_zeros() {
    let (facts, _) = tables();
    let q = QuerySpec {
        name: "test",
        sql: String::new(),
        fact_cols: vec!["amount", "dim_id"],
        filter: Some((Pred::LeI64(0, -1), vec![0])),
        join: None,
        agg: AggSpec {
            key: None,
            aggs: vec![Agg::Count, Agg::Sum(0)],
        },
    };
    let want = vec![(GroupKey::Unit, vec![0, 0])];
    let f = MemSource::new(&facts);
    assert_eq!(run_pull(&q, Box::new(&f), None).unwrap(), want);
    let f = MemSource::new(&facts);
    assert_eq!(run_push(&q, Box::new(&f), None).unwrap(), want);
    let f = MemSource::new(&facts);
    assert_eq!(run_push_parallel(&q, &f, None, 2), want);
}
