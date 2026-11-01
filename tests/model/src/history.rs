//! Random transaction histories and their execution against the model.
//!
//! A history is one fully deterministic interleaving of transactions on the `items` table.
//! Phase 2 replays the same [`Op`]s against the engine and compares [`OpResult`]s.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, Json, Row, RowId, Snapshot, TableId, Timestamp, Value,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::{Model, ModelTxn, TableDefInput};

/// Generator settings.
#[derive(Clone, Debug)]
pub struct HistoryConfig {
    /// Number of transactions in the history.
    pub transactions: usize,
    /// Maximum number of concurrently open transactions.
    pub max_open: usize,
    /// Number of data ops per transaction (before its commit or abort).
    pub ops_per_txn: Range<usize>,
    /// Keys are drawn uniformly from `0..key_space`.
    pub key_space: i64,
    /// Probability that a transaction ends with abort instead of commit.
    pub abort_ratio: f64,
    /// Probability that a transaction is read-only.
    pub read_only_ratio: f64,
    /// Probability of an [`Op::Gc`] at each step. With 0 the generator draws no extra random
    /// numbers, so histories are identical to those generated before `Op::Gc` existed.
    pub gc_ratio: f64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            transactions: 50,
            max_open: 4,
            ops_per_txn: 1..6,
            key_space: 16,
            abort_ratio: 0.1,
            read_only_ratio: 0.2,
            gc_ratio: 0.0,
        }
    }
}

/// Non-key column values of an `items` row. Equality compares `value` by bits, so NaN equals
/// itself and generated histories can be compared.
#[derive(Clone, Debug)]
pub struct RowSpec {
    /// `category` (NOT NULL).
    pub category: Arc<str>,
    /// `value`, `None` = NULL.
    pub value: Option<f64>,
    /// `payload` JSON text, `None` = NULL.
    pub payload: Option<String>,
}

impl PartialEq for RowSpec {
    fn eq(&self, other: &Self) -> bool {
        self.category == other.category
            && self.value.map(f64::to_bits) == other.value.map(f64::to_bits)
            && self.payload == other.payload
    }
}

impl RowSpec {
    /// The `items` row for `key`.
    ///
    /// # Panics
    ///
    /// Panics if `payload` is not valid JSON.
    pub fn to_row(&self, key: i64) -> Row {
        Row::new(vec![
            Value::Int64(key),
            Value::Text(self.category.clone()),
            self.value.map_or(Value::Null, Value::float),
            self.payload
                .as_deref()
                .map_or(Value::Null, |p| Value::Json(Json::parse(p).unwrap())),
        ])
    }
}

/// One step of a history. `txn` numbers transactions in begin order; `key` is the `id`
/// primary key.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Begin transaction `txn`.
    Begin { txn: u32 },
    /// Insert the row with `key`.
    Insert { txn: u32, key: i64, row: RowSpec },
    /// Update the row with `key`, if visible.
    Update { txn: u32, key: i64, row: RowSpec },
    /// Delete the row with `key`, if visible.
    Delete { txn: u32, key: i64 },
    /// Read the row with `key`.
    GetByPk { txn: u32, key: i64 },
    /// Read the whole table.
    Scan { txn: u32 },
    /// Commit.
    Commit { txn: u32 },
    /// Abort.
    Abort { txn: u32 },
    /// Garbage-collect old versions (a no-op for the model).
    Gc,
}

impl Op {
    /// The transaction this op belongs to (`None` for [`Op::Gc`]).
    pub fn txn(&self) -> Option<u32> {
        Some(match self {
            Op::Begin { txn }
            | Op::Insert { txn, .. }
            | Op::Update { txn, .. }
            | Op::Delete { txn, .. }
            | Op::GetByPk { txn, .. }
            | Op::Scan { txn }
            | Op::Commit { txn }
            | Op::Abort { txn } => *txn,
            Op::Gc => return None,
        })
    }
}

/// Outcome of one [`Op`].
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpResult {
    /// `Begin` succeeded.
    Begun { snapshot: Snapshot },
    /// `Insert` succeeded.
    Inserted(RowId),
    /// `Update` or `Delete` succeeded.
    Done,
    /// `Update` or `Delete` of a key the transaction cannot see.
    KeyNotVisible,
    /// A write failed (for example `DuplicateKey`).
    Failed(Error),
    /// `GetByPk` result.
    Row(Option<(RowId, Row)>),
    /// `Scan` result, in `RowId` order.
    Rows(Vec<(RowId, Row)>),
    /// `Commit` succeeded; `None` for a read-only commit.
    Committed(Option<Timestamp>),
    /// `Commit` failed.
    CommitFailed(Error),
    /// `Abort` done.
    Aborted,
    /// `Gc` done.
    Collected,
}

/// Name of the table every history runs against.
pub const ITEMS: &str = "items";

/// `items(id Int64 PK, category Text NOT NULL, value Float64 NULL, payload Json NULL)`.
pub fn items_table() -> TableDefInput {
    let col = |name: &str, data_type, nullable| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    };
    TableDefInput {
        name: ITEMS.to_owned(),
        columns: vec![
            col("id", DataType::Int64, false),
            col("category", DataType::Text, false),
            col("value", DataType::Float64, true),
            col("payload", DataType::Json, true),
        ],
        primary_key: ColumnId::ZERO,
    }
}

const CATEGORIES: [&str; 6] = ["books", "toys", "café", "日本", "ünïcödé", "α β"];
const SPECIAL_FLOATS: [f64; 5] = [f64::NAN, -0.0, 0.0, f64::INFINITY, f64::NEG_INFINITY];

fn gen_row(rng: &mut ChaCha8Rng) -> RowSpec {
    let category = Arc::from(CATEGORIES[rng.random_range(0..CATEGORIES.len())]);
    let value = match rng.random_range(0..10) {
        0 => None,
        1 => Some(SPECIAL_FLOATS[rng.random_range(0..SPECIAL_FLOATS.len())]),
        _ => Some(random_finite(rng)),
    };
    let payload = if rng.random_bool(0.3) {
        None
    } else {
        Some(gen_json(rng))
    };
    RowSpec {
        category,
        value,
        payload,
    }
}

/// A finite `f64` from random bits, so magnitudes and subnormals of every size occur.
fn random_finite(rng: &mut ChaCha8Rng) -> f64 {
    loop {
        let v = f64::from_bits(rng.random());
        if v.is_finite() {
            return v;
        }
    }
}

/// A small JSON object with up to 3 keys in random order and random whitespace.
fn gen_json(rng: &mut ChaCha8Rng) -> String {
    let mut keys = ["a", "b", "c"];
    let n = rng.random_range(0..=3);
    for i in 0..keys.len() {
        let j = rng.random_range(i..keys.len());
        keys.swap(i, j);
    }
    let ws = |rng: &mut ChaCha8Rng| [" ", "", "\n"][rng.random_range(0..3)];
    let mut out = String::from("{");
    for (i, key) in keys[..n].iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let value = match rng.random_range(0..3) {
            0 => rng.random_range(-100..100).to_string(),
            1 => format!("\"s{}\"", rng.random_range(0..10)),
            _ => rng.random_bool(0.5).to_string(),
        };
        out.push_str(&format!("{}\"{key}\":{}{value}", ws(rng), ws(rng)));
    }
    out.push('}');
    out
}

struct OpenTxn {
    txn: u32,
    read_only: bool,
    remaining: usize,
}

/// Generates a history from `seed`.
pub fn generate(seed: u64, cfg: &HistoryConfig) -> Vec<Op> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut ops = Vec::new();
    let mut open: Vec<OpenTxn> = Vec::new();
    let mut begun = 0usize;
    loop {
        if cfg.gc_ratio > 0.0 && rng.random_bool(cfg.gc_ratio) {
            ops.push(Op::Gc);
            continue;
        }
        let can_begin = begun < cfg.transactions && open.len() < cfg.max_open;
        if !can_begin && open.is_empty() {
            break;
        }
        if can_begin && (open.is_empty() || rng.random_bool(0.3)) {
            let txn = u32::try_from(begun).unwrap();
            begun += 1;
            open.push(OpenTxn {
                txn,
                read_only: rng.random_bool(cfg.read_only_ratio),
                remaining: rng.random_range(cfg.ops_per_txn.clone()),
            });
            ops.push(Op::Begin { txn });
            continue;
        }
        let i = rng.random_range(0..open.len());
        let t = &mut open[i];
        let txn = t.txn;
        if t.remaining == 0 {
            open.swap_remove(i);
            let abort = rng.random_bool(cfg.abort_ratio);
            ops.push(if abort {
                Op::Abort { txn }
            } else {
                Op::Commit { txn }
            });
            continue;
        }
        t.remaining -= 1;
        let key = rng.random_range(0..cfg.key_space);
        let op = if t.read_only {
            if rng.random_range(0..100) < 70 {
                Op::GetByPk { txn, key }
            } else {
                Op::Scan { txn }
            }
        } else {
            match rng.random_range(0..100) {
                0..30 => Op::Insert {
                    txn,
                    key,
                    row: gen_row(&mut rng),
                },
                30..55 => Op::Update {
                    txn,
                    key,
                    row: gen_row(&mut rng),
                },
                55..70 => Op::Delete { txn, key },
                70..90 => Op::GetByPk { txn, key },
                _ => Op::Scan { txn },
            }
        };
        ops.push(op);
    }
    ops
}

/// Something a history can run against: the model, or (in later phases) the engine.
///
/// Every method has the semantics of the Phase 0 model (`docs/specs/phase-0-foundations.md`).
pub trait HistoryTarget {
    /// An open transaction.
    type Txn;
    /// Creates a table (auto-commit DDL).
    fn create_table(&mut self, def: TableDefInput) -> Result<(TableId, Timestamp), Error>;
    /// Begins a transaction.
    fn begin(&mut self) -> Self::Txn;
    /// The transaction's snapshot.
    fn snapshot(&self, txn: &Self::Txn) -> Snapshot;
    /// Inserts a row.
    fn insert(&mut self, txn: &mut Self::Txn, table: TableId, row: Row) -> Result<RowId, Error>;
    /// Updates a row.
    fn update(
        &mut self,
        txn: &mut Self::Txn,
        table: TableId,
        id: RowId,
        row: Row,
    ) -> Result<(), Error>;
    /// Deletes a row.
    fn delete(&mut self, txn: &mut Self::Txn, table: TableId, id: RowId) -> Result<(), Error>;
    /// Reads the row with a primary key.
    fn get_by_pk(
        &self,
        txn: &Self::Txn,
        table: TableId,
        key: &Value,
    ) -> Result<Option<(RowId, Row)>, Error>;
    /// Reads the whole table.
    fn scan(&self, txn: &Self::Txn, table: TableId) -> Result<Vec<(RowId, Row)>, Error>;
    /// Commits.
    fn commit(&mut self, txn: Self::Txn) -> Result<Option<Timestamp>, Error>;
    /// Aborts.
    fn abort(&mut self, txn: Self::Txn);
    /// Garbage-collects old versions; must not change any result.
    fn gc(&mut self);
}

impl HistoryTarget for Model {
    type Txn = ModelTxn;
    fn create_table(&mut self, def: TableDefInput) -> Result<(TableId, Timestamp), Error> {
        Model::create_table(self, def)
    }
    fn begin(&mut self) -> ModelTxn {
        Model::begin(self)
    }
    fn snapshot(&self, txn: &ModelTxn) -> Snapshot {
        txn.snapshot()
    }
    fn insert(&mut self, txn: &mut ModelTxn, table: TableId, row: Row) -> Result<RowId, Error> {
        txn.insert(self, table, row)
    }
    fn update(
        &mut self,
        txn: &mut ModelTxn,
        table: TableId,
        id: RowId,
        row: Row,
    ) -> Result<(), Error> {
        txn.update(self, table, id, row)
    }
    fn delete(&mut self, txn: &mut ModelTxn, table: TableId, id: RowId) -> Result<(), Error> {
        txn.delete(self, table, id)
    }
    fn get_by_pk(
        &self,
        txn: &ModelTxn,
        table: TableId,
        key: &Value,
    ) -> Result<Option<(RowId, Row)>, Error> {
        txn.get_by_pk(self, table, key)
    }
    fn scan(&self, txn: &ModelTxn, table: TableId) -> Result<Vec<(RowId, Row)>, Error> {
        txn.scan(self, table)
    }
    fn commit(&mut self, txn: ModelTxn) -> Result<Option<Timestamp>, Error> {
        Model::commit(self, txn)
    }
    fn abort(&mut self, txn: ModelTxn) {
        Model::abort(self, txn);
    }
    fn gc(&mut self) {}
}

/// Executes a history on a fresh `items` table.
pub fn execute<T: HistoryTarget>(target: &mut T, ops: &[Op]) -> Vec<OpResult> {
    execute_with(target, ops, |_| {})
}

/// Like [`execute`], calling `after_end` after every commit (successful or not) and abort.
///
/// # Panics
///
/// Panics if the history is malformed (an op for a transaction that is not open).
pub fn execute_with<T: HistoryTarget>(
    target: &mut T,
    ops: &[Op],
    mut after_end: impl FnMut(&T),
) -> Vec<OpResult> {
    let (table, _) = target.create_table(items_table()).unwrap();
    let mut open: HashMap<u32, T::Txn> = HashMap::new();
    let mut results = Vec::with_capacity(ops.len());
    for op in ops {
        let Some(id) = op.txn() else {
            target.gc();
            results.push(OpResult::Collected);
            continue;
        };
        let result = match op {
            Op::Begin { .. } => {
                let txn = target.begin();
                let snapshot = target.snapshot(&txn);
                assert!(open.insert(id, txn).is_none(), "txn {id} begun twice");
                OpResult::Begun { snapshot }
            }
            Op::Insert { key, row, .. } => {
                let txn = open.get_mut(&id).unwrap();
                match target.insert(txn, table, row.to_row(*key)) {
                    Ok(row_id) => OpResult::Inserted(row_id),
                    Err(e) => OpResult::Failed(e),
                }
            }
            Op::Update { key, row, .. } => {
                let txn = open.get_mut(&id).unwrap();
                match target.get_by_pk(txn, table, &Value::Int64(*key)).unwrap() {
                    None => OpResult::KeyNotVisible,
                    Some((row_id, _)) => {
                        match target.update(txn, table, row_id, row.to_row(*key)) {
                            Ok(()) => OpResult::Done,
                            Err(e) => OpResult::Failed(e),
                        }
                    }
                }
            }
            Op::Delete { key, .. } => {
                let txn = open.get_mut(&id).unwrap();
                match target.get_by_pk(txn, table, &Value::Int64(*key)).unwrap() {
                    None => OpResult::KeyNotVisible,
                    Some((row_id, _)) => match target.delete(txn, table, row_id) {
                        Ok(()) => OpResult::Done,
                        Err(e) => OpResult::Failed(e),
                    },
                }
            }
            Op::GetByPk { key, .. } => OpResult::Row(
                target
                    .get_by_pk(&open[&id], table, &Value::Int64(*key))
                    .unwrap(),
            ),
            Op::Scan { .. } => OpResult::Rows(target.scan(&open[&id], table).unwrap()),
            Op::Commit { .. } => {
                let txn = open.remove(&id).unwrap();
                let result = match target.commit(txn) {
                    Ok(ts) => OpResult::Committed(ts),
                    Err(e) => OpResult::CommitFailed(e),
                };
                after_end(target);
                result
            }
            Op::Abort { .. } => {
                target.abort(open.remove(&id).unwrap());
                after_end(target);
                OpResult::Aborted
            }
            Op::Gc => unreachable!("handled above"),
        };
        results.push(result);
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_is_deterministic_and_well_formed() {
        let cfg = HistoryConfig::default();
        let ops = generate(7, &cfg);
        assert_eq!(ops, generate(7, &cfg));
        assert_ne!(ops, generate(8, &cfg));
        let begins = ops.iter().filter(|o| matches!(o, Op::Begin { .. })).count();
        let ends = ops
            .iter()
            .filter(|o| matches!(o, Op::Commit { .. } | Op::Abort { .. }))
            .count();
        assert_eq!((begins, ends), (cfg.transactions, cfg.transactions));
    }

    #[test]
    fn execution_produces_one_result_per_op() {
        let ops = generate(1, &HistoryConfig::default());
        let results = execute(&mut Model::new(), &ops);
        assert_eq!(results.len(), ops.len());
    }

    #[test]
    fn gc_ops_are_generated_only_when_enabled() {
        let cfg = HistoryConfig::default();
        assert!(!generate(3, &cfg).contains(&Op::Gc));
        let with_gc = HistoryConfig {
            gc_ratio: 0.05,
            ..cfg
        };
        let ops = generate(3, &with_gc);
        assert!(ops.contains(&Op::Gc));
        let results = execute(&mut Model::new(), &ops);
        assert_eq!(
            results
                .iter()
                .filter(|r| **r == OpResult::Collected)
                .count(),
            ops.iter().filter(|o| **o == Op::Gc).count()
        );
    }

    #[test]
    fn generated_json_is_valid() {
        let mut rng = ChaCha8Rng::seed_from_u64(3);
        for _ in 0..200 {
            let text = gen_json(&mut rng);
            assert!(Json::parse(&text).is_ok(), "{text}");
        }
    }

    /// Statistical check of the generator's distributions over many histories.
    #[test]
    fn generator_distributions() {
        let cfg = HistoryConfig::default();
        let (mut data_ops, mut kinds) = (0f64, [0f64; 5]);
        let (mut txns, mut no_write_txns, mut aborts) = (0f64, 0f64, 0f64);
        let (mut rows, mut null_values, mut special_values, mut null_payloads) =
            (0f64, 0f64, 0f64, 0f64);
        let indicator = |b: bool| f64::from(u8::from(b));
        for seed in 0..2_000 {
            let mut writes: HashMap<u32, bool> = HashMap::new();
            for op in &generate(seed, &cfg) {
                let kind = match op {
                    Op::Begin { txn } => {
                        writes.insert(*txn, false);
                        continue;
                    }
                    Op::Gc => continue,
                    Op::Commit { txn } | Op::Abort { txn } => {
                        txns += 1.0;
                        aborts += indicator(matches!(op, Op::Abort { .. }));
                        no_write_txns += indicator(!writes[txn]);
                        continue;
                    }
                    Op::Insert { .. } => 0,
                    Op::Update { .. } => 1,
                    Op::Delete { .. } => 2,
                    Op::GetByPk { .. } => 3,
                    Op::Scan { .. } => 4,
                };
                data_ops += 1.0;
                kinds[kind] += 1.0;
                if kind < 3 {
                    writes.insert(op.txn().unwrap(), true);
                }
                if let Op::Insert { row, .. } | Op::Update { row, .. } = op {
                    rows += 1.0;
                    null_values += indicator(row.value.is_none());
                    special_values +=
                        indicator(row.value.is_some_and(|v| !v.is_finite() || v == 0.0));
                    null_payloads += indicator(row.payload.is_none());
                }
            }
        }
        let close = |name: &str, actual: f64, expected: f64| {
            assert!(
                (actual - expected).abs() < 0.01,
                "{name}: {actual:.4}, expected {expected:.4}"
            );
        };
        // Data ops: 80 % from writing transactions (30/25/15/20/10), 20 % read-only (70/30).
        for (i, expected) in [0.24, 0.20, 0.12, 0.30, 0.14].into_iter().enumerate() {
            close(&format!("op kind {i}"), kinds[i] / data_ops, expected);
        }
        // Read-only 20 %, plus writing transactions (1..=5 ops) that drew only reads:
        // 0.8 * mean(0.3^n for n in 1..=5).
        let only_reads = (1..=5).map(|n| 0.3f64.powi(n)).sum::<f64>() / 5.0;
        close(
            "no-write transactions",
            no_write_txns / txns,
            0.2 + 0.8 * only_reads,
        );
        close("aborts", aborts / txns, 0.1);
        close("mean data ops per txn / 10", data_ops / txns / 10.0, 0.3);
        close("NULL value", null_values / rows, 0.1);
        close("special value", special_values / rows, 0.1);
        close("NULL payload", null_payloads / rows, 0.3);
    }
}
