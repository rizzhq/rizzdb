//! Randomized histories checked by an independent shadow.
//!
//! The shadow re-derives every expected result from the `Op` log alone, at key level, without
//! using model internals. It then checks the model's `OpResult`s in both directions: every
//! failure must be justified and every success must be allowed.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rizzdb_core::{
    CatalogVersion, ConflictTarget, DataType, Error, Key, Row, RowId, TableId, Timestamp, Value,
};
use rizzdb_model::Model;
use rizzdb_model::history::{HistoryConfig, Op, OpResult, execute_with, generate};
use rizzdb_model::seed;

const HISTORIES: usize = 10_000;
const TABLE: TableId = TableId::ZERO;

type State = BTreeMap<i64, (RowId, Row)>;

struct Commit {
    ts: Timestamp,
    effects: BTreeMap<i64, Option<(RowId, Row)>>,
}

struct Txn {
    read_ts: Timestamp,
    start: State,
    view: State,
    touched: BTreeSet<i64>,
    deleted: BTreeSet<i64>,
    own_inserts: BTreeSet<RowId>,
    has_write_ops: bool,
}

#[derive(Debug, Default)]
struct Counts {
    writing_commits: u64,
    key_not_visible: u64,
    duplicate_key: u64,
    aborts: u64,
    no_write_txns: u64,
    row_conflicts: u64,
    key_conflicts: u64,
    cancelled_write_sets: u64,
    delete_then_reinsert: u64,
}

struct Shadow {
    /// Latest commit timestamp; 1 is the `create_table` of `items`.
    last_ts: Timestamp,
    commits: Vec<Commit>,
    next_sequence: u64,
    txns: HashMap<u32, Txn>,
}

impl Shadow {
    fn new() -> Self {
        Self {
            last_ts: Timestamp::new(1),
            commits: Vec::new(),
            next_sequence: 0,
            txns: HashMap::new(),
        }
    }

    fn state_at(&self, ts: Timestamp) -> State {
        let mut state = State::new();
        for commit in self.commits.iter().take_while(|c| c.ts <= ts) {
            for (key, effect) in &commit.effects {
                match effect {
                    Some(entry) => state.insert(*key, entry.clone()),
                    None => state.remove(key),
                };
            }
        }
        state
    }

    fn check(&mut self, op: &Op, result: &OpResult, counts: &mut Counts) {
        let Some(id) = op.txn() else {
            assert_eq!(result, &OpResult::Collected);
            return;
        };
        match op {
            Op::Begin { .. } => {
                let OpResult::Begun { snapshot } = result else {
                    panic!("{op:?} -> {result:?}")
                };
                // (f) snapshot is the latest commit, with the catalog after `create_table`.
                assert_eq!(snapshot.read_ts, self.last_ts, "{op:?}");
                assert_eq!(snapshot.catalog_version, CatalogVersion::new(1), "{op:?}");
                let start = self.state_at(snapshot.read_ts);
                self.txns.insert(
                    id,
                    Txn {
                        read_ts: snapshot.read_ts,
                        view: start.clone(),
                        start,
                        touched: BTreeSet::new(),
                        deleted: BTreeSet::new(),
                        own_inserts: BTreeSet::new(),
                        has_write_ops: false,
                    },
                );
            }
            Op::Insert { key, row, .. } => {
                let txn = self.txns.get_mut(&id).unwrap();
                txn.has_write_ops = true;
                if txn.view.contains_key(key) {
                    assert_eq!(
                        result,
                        &OpResult::Failed(Error::DuplicateKey { table: TABLE }),
                        "{op:?}"
                    );
                    counts.duplicate_key += 1;
                } else {
                    // (g) sequences are allocated densely across all transactions.
                    let expected = RowId::new(self.next_sequence);
                    assert_eq!(result, &OpResult::Inserted(expected), "{op:?}");
                    self.next_sequence += 1;
                    txn.view.insert(*key, (expected, row.to_row(*key)));
                    txn.own_inserts.insert(expected);
                    txn.touched.insert(*key);
                    if txn.deleted.contains(key) {
                        counts.delete_then_reinsert += 1;
                    }
                }
            }
            Op::Update { key, row, .. } => {
                let txn = self.txns.get_mut(&id).unwrap();
                txn.has_write_ops = true;
                match txn.view.get(key) {
                    None => {
                        assert_eq!(result, &OpResult::KeyNotVisible, "{op:?}");
                        counts.key_not_visible += 1;
                    }
                    Some((row_id, _)) => {
                        assert_eq!(result, &OpResult::Done, "{op:?}");
                        let row_id = *row_id;
                        txn.view.insert(*key, (row_id, row.to_row(*key)));
                        txn.touched.insert(*key);
                    }
                }
            }
            Op::Delete { key, .. } => {
                let txn = self.txns.get_mut(&id).unwrap();
                txn.has_write_ops = true;
                if txn.view.remove(key).is_some() {
                    assert_eq!(result, &OpResult::Done, "{op:?}");
                    txn.touched.insert(*key);
                    txn.deleted.insert(*key);
                } else {
                    assert_eq!(result, &OpResult::KeyNotVisible, "{op:?}");
                    counts.key_not_visible += 1;
                }
            }
            Op::GetByPk { key, .. } => {
                let expected = self.txns[&id].view.get(key).cloned();
                assert_eq!(result, &OpResult::Row(expected), "{op:?}");
            }
            Op::Scan { .. } => {
                let mut expected: Vec<(RowId, Row)> =
                    self.txns[&id].view.values().cloned().collect();
                expected.sort_by_key(|(row_id, _)| *row_id);
                assert_eq!(result, &OpResult::Rows(expected), "{op:?}");
            }
            Op::Commit { .. } => {
                let txn = self.txns.remove(&id).unwrap();
                self.check_commit(op, &txn, result, counts);
            }
            Op::Gc
            | Op::AlterItems { .. }
            | Op::CreateOrdered { .. }
            | Op::DropOrdered { .. }
            | Op::CreateFacet
            | Op::DropFacet
            | Op::CreateIdIndex
            | Op::CreateFts
            | Op::DropFts
            | Op::CreateJsonBitmap
            | Op::DropJsonBitmap
            | Op::CreateExtraTable
            | Op::AlterExtraTable { .. }
            | Op::TruncateExtraTable
            | Op::DropExtraTable
            | Op::BulkLoadExtra { .. } => unreachable!("handled above"),
            Op::ScanRange { .. }
            | Op::GetMany { .. }
            | Op::IndexLookup { .. }
            | Op::Facets { .. }
            | Op::FacetCounts { .. }
            | Op::BitmapQuery { .. }
            | Op::Query { .. }
            | Op::LineInsert { .. }
            | Op::LineUpdate { .. }
            | Op::LineDelete { .. }
            | Op::LineGet { .. }
            | Op::UpdateColumns { .. }
            | Op::ScanPrefix { .. }
            | Op::LinesScanRange { .. }
            | Op::CodeInsert { .. }
            | Op::CodeDelete { .. }
            | Op::CodeGet { .. }
            | Op::CodeScanPrefix { .. }
            | Op::CodeScanRange { .. }
            | Op::IndexRead { .. }
            | Op::GetByUnique { .. }
            | Op::FtsSearch { .. }
            | Op::JsonBitmapQuery { .. }
            | Op::ExtraInsert { .. }
            | Op::ExtraUpdate { .. }
            | Op::ExtraDelete { .. }
            | Op::ExtraGet { .. }
            | Op::ExtraScan { .. } => {
                unreachable!("the shadow model runs without these")
            }
            Op::Pump { .. } | Op::RebuildIndex => unreachable!("handled above"),
            Op::Abort { .. } => {
                let txn = self.txns.remove(&id).unwrap();
                assert_eq!(result, &OpResult::Aborted);
                counts.aborts += 1;
                if !txn.has_write_ops {
                    counts.no_write_txns += 1;
                }
            }
        }
    }

    fn check_commit(&mut self, op: &Op, txn: &Txn, result: &OpResult, counts: &mut Counts) {
        if !txn.has_write_ops {
            counts.no_write_txns += 1;
        }
        // Net write set at key level: an insert of a key absent from the snapshot that is gone
        // again at the end cancels out.
        let net: BTreeSet<i64> = txn
            .touched
            .iter()
            .copied()
            .filter(|k| txn.start.contains_key(k) || txn.view.contains_key(k))
            .collect();
        if net.is_empty() {
            // (h) read-only exactly when the net write set is empty.
            assert_eq!(result, &OpResult::Committed(None), "{op:?}");
            if !txn.touched.is_empty() {
                counts.cancelled_write_sets += 1;
            }
            return;
        }
        let touched_after: BTreeSet<i64> = self
            .commits
            .iter()
            .filter(|c| c.ts > txn.read_ts)
            .flat_map(|c| c.effects.keys().copied())
            .collect();
        // (c, d) conflicts are justified, and the target follows the commit-step order.
        let row_conflict = net
            .iter()
            .filter(|k| touched_after.contains(k))
            .filter_map(|k| txn.start.get(k).map(|(row_id, _)| *row_id))
            .min();
        if let Some(row_id) = row_conflict {
            let target = ConflictTarget::Row(row_id);
            assert_eq!(
                result,
                &OpResult::CommitFailed(Error::WriteConflict {
                    table: TABLE,
                    target
                }),
                "{op:?}"
            );
            counts.row_conflicts += 1;
            return;
        }
        let key_conflict = net.iter().copied().find(|k| {
            touched_after.contains(k)
                && txn
                    .view
                    .get(k)
                    .is_some_and(|(row_id, _)| txn.own_inserts.contains(row_id))
        });
        if let Some(key) = key_conflict {
            let target = ConflictTarget::Key(
                Key::encode_typed(&[DataType::Int64], &[Value::Int64(key)]).unwrap(),
            );
            assert_eq!(
                result,
                &OpResult::CommitFailed(Error::WriteConflict {
                    table: TABLE,
                    target
                }),
                "{op:?}"
            );
            counts.key_conflicts += 1;
            return;
        }
        // (d) commit timestamps are dense.
        let ts = self.last_ts.next();
        assert_eq!(result, &OpResult::Committed(Some(ts)), "{op:?}");
        self.last_ts = ts;
        let effects = net.iter().map(|k| (*k, txn.view.get(k).cloned())).collect();
        self.commits.push(Commit { ts, effects });
        counts.writing_commits += 1;
    }
}

fn check_history(seed: u64, counts: &mut Counts) {
    let ops = generate(seed, &HistoryConfig::default());
    let mut model = Model::new();
    // (e) structural invariants after every commit and abort.
    let results = execute_with(&mut model, &ops, Model::check_invariants);
    assert_eq!(results.len(), ops.len());
    let mut shadow = Shadow::new();
    for (op, result) in ops.iter().zip(&results) {
        shadow.check(op, result, counts);
    }
}

#[test]
fn slow_random_histories_match_shadow() {
    let mut counts = Counts::default();
    seed::for_each_seed(HISTORIES, |seed| check_history(seed, &mut counts));
    eprintln!("{counts:#?}");
    if seed::env_seed().is_some() {
        return; // a single reproduced history cannot reach the run-wide minimums
    }
    // About 25 % of the counts observed on 2026-10-31 (see the spec's Implementation notes).
    let minimums = [
        ("writing commits", counts.writing_commits, 52_000),
        ("KeyNotVisible", counts.key_not_visible, 69_000),
        ("DuplicateKey", counts.duplicate_key, 38_000),
        ("aborts", counts.aborts, 12_500),
        ("no-write transactions", counts.no_write_txns, 33_000),
        ("WriteConflict(Row)", counts.row_conflicts, 4_100),
        ("WriteConflict(Key)", counts.key_conflicts, 3_200),
        ("cancelled write sets", counts.cancelled_write_sets, 250),
        ("delete then re-insert", counts.delete_then_reinsert, 450),
    ];
    for (name, actual, minimum) in minimums {
        assert!(
            actual >= minimum,
            "coverage: {name} = {actual}, expected at least {minimum}"
        );
    }
}
