//! The measured queries, each built in both models from one description.

use std::sync::Arc;

use rizzdb_core::{Result, Value};

use crate::kernels::{Agg, AggSpec, GroupKey, JoinTable, Pred};
use crate::source::{MemSource, Source};
use crate::{pull, push};

/// A filter and the columns passed on.
pub type FilterSpec = (Pred, Vec<usize>);

/// The join of a query: `facts` probes a table built from another table.
#[derive(Clone, Debug)]
pub struct JoinSpec {
    /// The build table.
    pub table: &'static str,
    /// The build table's scanned columns.
    pub cols: Vec<&'static str>,
    /// A filter on the build side.
    pub filter: Option<FilterSpec>,
    /// The build side's key column and payload columns (after its filter).
    pub build: (usize, Vec<usize>),
    /// The probe side's key column and passed-on columns (after its filter).
    pub probe: (usize, Vec<usize>),
}

/// One query: a scan of `facts`, an optional filter, an optional join and an aggregate.
#[derive(Clone, Debug)]
pub struct QuerySpec {
    /// Its name in the results.
    pub name: &'static str,
    /// The same query in SQL, for the engine.
    pub sql: String,
    /// The scanned columns of `facts`.
    pub fact_cols: Vec<&'static str>,
    /// A filter on `facts`.
    pub filter: Option<FilterSpec>,
    /// A join.
    pub join: Option<JoinSpec>,
    /// The aggregate over the result (column positions after filter and join).
    pub agg: AggSpec,
}

/// A query's groups in key order.
pub type Groups = Vec<(GroupKey, Vec<i128>)>;

/// The queries, for a `facts` table whose `amount` is uniform in `1..=amount_max`.
pub fn queries(amount_max: i64) -> Vec<QuerySpec> {
    let share = |s: f64| ((amount_max as f64) * s).max(1.0) as i64;
    let count_sum = |key| AggSpec {
        key,
        aggs: vec![Agg::Count, Agg::Sum(0)],
    };
    let filter = |name: &'static str, s: f64| QuerySpec {
        name,
        sql: format!(
            "SELECT COUNT(*) AS n, SUM(qty) AS q FROM facts WHERE amount <= {}",
            share(s)
        ),
        fact_cols: vec!["amount", "qty"],
        filter: Some((Pred::LeI64(0, share(s)), vec![1])),
        join: None,
        agg: count_sum(None),
    };
    vec![
        QuerySpec {
            name: "sum",
            sql: "SELECT COUNT(*) AS n, SUM(amount) AS s FROM facts".into(),
            fact_cols: vec!["amount"],
            filter: None,
            join: None,
            agg: count_sum(None),
        },
        filter("filter 1 %", 0.01),
        filter("filter 10 %", 0.1),
        filter("filter 50 %", 0.5),
        QuerySpec {
            name: "two predicates",
            sql: "SELECT COUNT(*) AS n, SUM(qty) AS q FROM facts WHERE flag = true AND qty >= 15"
                .into(),
            fact_cols: vec!["flag", "qty"],
            filter: Some((
                Pred::And(
                    Box::new(Pred::EqBool(0, true)),
                    Box::new(Pred::GeI64(1, 15)),
                ),
                vec![1],
            )),
            join: None,
            agg: count_sum(None),
        },
        QuerySpec {
            name: "text equality",
            sql: "SELECT COUNT(*) AS n, SUM(amount) AS s FROM facts WHERE status = 'shipped'"
                .into(),
            fact_cols: vec!["status", "amount"],
            filter: Some((Pred::EqText(0, Arc::from("shipped")), vec![1])),
            join: None,
            agg: count_sum(None),
        },
        QuerySpec {
            name: "group by 10 integers",
            sql: "SELECT grp, COUNT(*) AS n, SUM(amount) AS s FROM facts GROUP BY grp".into(),
            fact_cols: vec!["amount", "grp"],
            filter: None,
            join: None,
            agg: count_sum(Some((1, false))),
        },
        QuerySpec {
            name: "group by 5 texts",
            sql: "SELECT status, COUNT(*) AS n, SUM(amount) AS s FROM facts GROUP BY status".into(),
            fact_cols: vec!["amount", "status"],
            filter: None,
            join: None,
            agg: count_sum(Some((1, true))),
        },
        QuerySpec {
            name: "group by 1000 texts",
            sql: "SELECT tag, COUNT(*) AS n, SUM(qty) AS q FROM facts GROUP BY tag".into(),
            fact_cols: vec!["qty", "tag"],
            filter: None,
            join: None,
            agg: count_sum(Some((1, true))),
        },
        QuerySpec {
            name: "group by 100k integers",
            sql: "SELECT big_id, COUNT(*) AS n, SUM(amount) AS s FROM facts GROUP BY big_id".into(),
            fact_cols: vec!["amount", "big_id"],
            filter: None,
            join: None,
            agg: count_sum(Some((1, false))),
        },
        QuerySpec {
            name: "join to 1000 rows, group",
            sql: "SELECT d.region, COUNT(*) AS n, SUM(f.amount) AS s FROM facts f JOIN dims d \
                  ON d.id = f.dim_id GROUP BY d.region"
                .into(),
            fact_cols: vec!["amount", "dim_id"],
            filter: None,
            join: Some(JoinSpec {
                table: "dims",
                cols: vec!["id", "region"],
                filter: None,
                build: (0, vec![1]),
                probe: (1, vec![0]),
            }),
            agg: count_sum(Some((1, true))),
        },
        QuerySpec {
            name: "join to 100k rows, group",
            sql: "SELECT b.segment, COUNT(*) AS n, SUM(f.qty) AS q FROM facts f JOIN big_dims b \
                  ON b.id = f.big_id GROUP BY b.segment"
                .into(),
            fact_cols: vec!["qty", "big_id"],
            filter: None,
            join: Some(JoinSpec {
                table: "big_dims",
                cols: vec!["id", "segment"],
                filter: None,
                build: (0, vec![1]),
                probe: (1, vec![0]),
            }),
            agg: count_sum(Some((1, true))),
        },
        QuerySpec {
            name: "filtered join",
            sql: format!(
                "SELECT d.name, COUNT(*) AS n, SUM(f.amount) AS s FROM facts f JOIN dims d ON \
                 d.id = f.dim_id WHERE f.amount <= {} AND d.weight >= 90 GROUP BY d.name",
                share(0.01)
            ),
            fact_cols: vec!["amount", "dim_id"],
            filter: Some((Pred::LeI64(0, share(0.01)), vec![0, 1])),
            join: Some(JoinSpec {
                table: "dims",
                cols: vec!["id", "name", "weight"],
                filter: Some((Pred::GeI64(2, 90), vec![0, 1])),
                build: (0, vec![1]),
                probe: (1, vec![0]),
            }),
            agg: count_sum(Some((1, true))),
        },
    ]
}

/// Runs `q` as a pull tree.
pub fn run_pull<'a>(
    q: &QuerySpec,
    facts: Box<dyn Source + 'a>,
    build: Option<Box<dyn Source + 'a>>,
) -> Result<Groups> {
    let filtered =
        |src: Box<dyn Source + 'a>, f: &Option<FilterSpec>| -> Box<dyn pull::PullOp + 'a> {
            let scan = Box::new(pull::Scan(src));
            match f {
                Some((pred, keep)) => Box::new(pull::Filter {
                    child: scan,
                    pred: pred.clone(),
                    keep: keep.clone(),
                }),
                None => scan,
            }
        };
    let mut root = filtered(facts, &q.filter);
    if let (Some(j), Some(build)) = (&q.join, build) {
        root = Box::new(pull::HashJoin {
            build: filtered(build, &j.filter),
            probe: root,
            build_cols: j.build.clone(),
            probe_cols: j.probe.clone(),
            table: None,
        });
    }
    pull::aggregate(root, q.agg.clone())
}

fn filter_of(f: &Option<FilterSpec>) -> Option<push::Filter> {
    f.as_ref().map(|(pred, keep)| push::Filter {
        pred: pred.clone(),
        keep: keep.clone(),
    })
}

/// The transforms of the probe pipeline of `q`, handed to `run`.
fn probe_pipeline<R>(
    q: &QuerySpec,
    table: Option<&JoinTable>,
    run: impl FnOnce(&[&dyn push::Transform]) -> R,
) -> R {
    let filter = filter_of(&q.filter);
    let probe = q.join.as_ref().zip(table).map(|(j, table)| push::Probe {
        table,
        cols: j.probe.clone(),
    });
    let mut transforms: Vec<&dyn push::Transform> = Vec::new();
    if let Some(f) = &filter {
        transforms.push(f);
    }
    if let Some(p) = &probe {
        transforms.push(p);
    }
    run(&transforms)
}

/// Runs `q` as push pipelines on the calling thread: the build pipeline, then the probe one.
pub fn run_push<'a>(
    q: &QuerySpec,
    facts: Box<dyn Source + 'a>,
    build: Option<Box<dyn Source + 'a>>,
) -> Result<Groups> {
    let table = match (&q.join, build) {
        (Some(j), Some(build)) => {
            let filter = filter_of(&j.filter);
            let transforms: Vec<&dyn push::Transform> =
                filter.iter().map(|f| f as &dyn push::Transform).collect();
            Some(push::run(
                build,
                &transforms,
                &push::BuildSink(j.build.0, j.build.1.clone()),
            )?)
        }
        _ => None,
    };
    probe_pipeline(q, table.as_ref(), |t| {
        push::run(facts, t, &push::AggSink(q.agg.clone()))
    })
}

/// Runs `q` as push pipelines on `threads` threads over chunks in memory.
pub fn run_push_parallel(
    q: &QuerySpec,
    facts: &MemSource<'_>,
    build: Option<&MemSource<'_>>,
    threads: usize,
) -> Groups {
    let table = q.join.as_ref().zip(build).map(|(j, build)| {
        let filter = filter_of(&j.filter);
        let transforms: Vec<&dyn push::Transform> =
            filter.iter().map(|f| f as &dyn push::Transform).collect();
        let sink = push::BuildSink(j.build.0, j.build.1.clone());
        push::run_parallel(build, &transforms, &sink, threads)
    });
    probe_pipeline(q, table.as_ref(), |t| {
        push::run_parallel(facts, t, &push::AggSink(q.agg.clone()), threads)
    })
}

/// The engine's rows of `q.sql` as groups in key order.
pub fn groups_of_rows(q: &QuerySpec, rows: Vec<Vec<Value>>) -> Groups {
    let number = |v: &Value| -> i128 {
        match v {
            Value::Null => 0,
            Value::Int64(x) => i128::from(*x),
            Value::Decimal(d) => d.units() / 10i128.pow(u32::from(d.scale())),
            other => panic!("not an integer: {other:?}"),
        }
    };
    let mut out: Groups = rows
        .into_iter()
        .map(|row| {
            let (key, rest) = match (q.agg.key, row.split_first()) {
                (Some(_), Some((Value::Int64(k), rest))) => (GroupKey::Int(*k), rest),
                (Some(_), Some((Value::Text(k), rest))) => (GroupKey::Text(k.clone()), rest),
                (None, _) => (GroupKey::Unit, row.as_slice()),
                (Some(_), other) => panic!("unexpected key: {other:?}"),
            };
            (key, rest.iter().map(number).collect())
        })
        .collect();
    out.sort();
    out
}
