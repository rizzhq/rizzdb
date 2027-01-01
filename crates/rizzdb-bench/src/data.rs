//! The experiment table and its generator.

use std::sync::Arc;

use rand::RngExt;
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Json, Result, Row, TableDefInput, TableId, Value,
};
use rizzdb_txn::Engine;

/// The experiment table.
pub const ITEMS: TableId = TableId::ZERO;
/// Number of categories.
pub const CATEGORIES: usize = 1_000;
/// Zipf exponent.
pub const ZIPF_S: f64 = 1.1;

/// `items(id Int64 PK, category Text NOT NULL, value Int64 NULL, payload Json NULL)`.
pub fn items_table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("items"),
        columns: vec![
            col("id", DataType::Int64, false),
            col("category", DataType::Text, false),
            col("value", DataType::Int64, true),
            col("payload", DataType::Json, true),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

/// Category names and a Zipf sampler over them.
pub struct Zipf {
    names: Vec<Arc<str>>,
    cumulative: Vec<f64>,
}

impl Default for Zipf {
    fn default() -> Self {
        Self::new(CATEGORIES, ZIPF_S)
    }
}

impl Zipf {
    /// `n` categories `c0000…` with weights `1 / rank^s`.
    pub fn new(n: usize, s: f64) -> Self {
        let mut total = 0.0;
        let cumulative = (1..=n)
            .map(|rank| {
                #[allow(clippy::cast_precision_loss)]
                let w = 1.0 / (rank as f64).powf(s);
                total += w;
                total
            })
            .collect::<Vec<_>>();
        let cumulative = cumulative.into_iter().map(|c| c / total).collect();
        let names = (0..n).map(|i| Arc::from(format!("c{i:04}"))).collect();
        Self { names, cumulative }
    }

    /// The expected share of rank `i` (0-based).
    pub fn share(&self, i: usize) -> f64 {
        self.cumulative[i] - if i == 0 { 0.0 } else { self.cumulative[i - 1] }
    }

    /// Category name of rank `i`.
    pub fn name(&self, i: usize) -> &Arc<str> {
        &self.names[i]
    }

    /// Draws a rank.
    pub fn sample(&self, rng: &mut ChaCha8Rng) -> usize {
        let u: f64 = rng.random();
        self.cumulative
            .partition_point(|c| *c < u)
            .min(self.names.len() - 1)
    }
}

/// A generated row with primary key `id`.
pub fn gen_row(rng: &mut ChaCha8Rng, zipf: &Zipf, id: i64) -> Row {
    let category = Value::Text(zipf.name(zipf.sample(rng)).clone());
    let value = if rng.random_bool(0.01) {
        Value::Null
    } else {
        Value::Int64(rng.random_range(0..1_000_000))
    };
    let payload = if rng.random_bool(0.5) {
        Value::Null
    } else {
        let text = format!(
            r#"{{"n":{},"tag":"t{}"}}"#,
            rng.random_range(0..1000),
            rng.random_range(0..10)
        );
        Value::Json(Json::parse(&text).expect("valid JSON"))
    };
    Row::new(vec![Value::Int64(id), category, value, payload])
}

/// Loads ids `0..n` in commits of `batch` rows through the normal commit path; returns the
/// commits for the shadow oracle.
pub fn load(
    engine: &Engine,
    rng: &mut ChaCha8Rng,
    zipf: &Zipf,
    n: i64,
    batch: i64,
) -> Result<Vec<crate::shadow::Commit>> {
    let mut commits = Vec::new();
    let mut id = 0;
    while id < n {
        let mut tx = engine.begin();
        let mut changes = Vec::new();
        for k in id..(id + batch).min(n) {
            let row = gen_row(rng, zipf, k);
            changes.push(crate::shadow::change_of(&row));
            tx.insert(ITEMS, row)?;
        }
        let ts = tx
            .commit()?
            .expect("a write transaction commits at a timestamp");
        commits.push(crate::shadow::Commit { ts, changes });
        id += batch;
    }
    Ok(commits)
}
