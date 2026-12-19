//! Shrinking stateful operation-sequence `proptest` for `rizzdb-lsm`: flushes, multi-level
//! compactions, snapshot pins / tombstone GC horizons, crash/reopen via `SimVfs::crash`, and
//! point + range read verification against an exact in-memory MVCC model.

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{TableId, Timestamp};
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::RunRef;
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_lsm::run::encode_owner_value;
use rizzdb_lsm::{
    Compaction, CompactionConfig, LEVELS, LevelEdit, Levels, Origin, Picker, RunCursor, RunHandle,
    RunOptions, RunValue, RunWriter, Seek, Tree, point_read_value,
};

const TABLE: TableId = TableId::new(41);
const IDX: Tree = Tree::Index(rizzdb_core::IndexId::ZERO);
const KEY_SPACE: u8 = 12;

#[derive(Clone, Debug)]
enum LsmOp {
    Put { key: u8 },
    Delete { key: u8 },
    Flush,
    Compact { keep_tombstones: bool },
    PinSnapshot,
    ReleaseOldestPin,
    CrashReopen { crash_seed: u64 },
}

fn lsm_op_strategy() -> impl Strategy<Value = LsmOp> {
    prop_oneof![
        5 => (0..KEY_SPACE).prop_map(|key| LsmOp::Put { key }),
        3 => (0..KEY_SPACE).prop_map(|key| LsmOp::Delete { key }),
        3 => Just(LsmOp::Flush),
        3 => any::<bool>().prop_map(|keep_tombstones| LsmOp::Compact { keep_tombstones }),
        2 => Just(LsmOp::PinSnapshot),
        2 => Just(LsmOp::ReleaseOldestPin),
        2 => any::<u64>().prop_map(|crash_seed| LsmOp::CrashReopen { crash_seed }),
    ]
}

fn key_bytes(k: u8) -> Vec<u8> {
    let mut out = format!("k{k:02}").into_bytes();
    out.extend_from_slice(&u64::from(k).to_be_bytes());
    out
}

fn apply_edit(levels: &Levels, edit: &LevelEdit, added: Vec<Arc<RunHandle>>) -> Levels {
    let mut vecs: Vec<Vec<Arc<RunHandle>>> =
        (0..LEVELS).map(|l| levels.level(l).to_vec()).collect();
    for &(l, id) in &edit.removed {
        vecs[l].retain(|r| r.id() != id);
    }
    if edit.level == 0 {
        for run in added.into_iter().rev() {
            vecs[0].insert(0, run);
        }
    } else {
        vecs[edit.level].extend(added);
        vecs[edit.level].sort_by(|a, b| a.props().min_key.cmp(&b.props().min_key));
    }
    Levels::new(IDX, TABLE, vecs).unwrap()
}

/// Model: for each key, versions in descending timestamp order `(ts, Option<owner>)`.
#[derive(Default)]
struct LsmModel {
    versions: BTreeMap<Vec<u8>, Vec<(u64, Option<u64>)>>,
}

impl LsmModel {
    fn record(&mut self, key: Vec<u8>, ts: u64, val: Option<u64>) {
        let list = self.versions.entry(key).or_default();
        list.push((ts, val));
        list.sort_by_key(|a| std::cmp::Reverse(a.0));
    }

    fn visible_at(&self, key: &[u8], read_ts: u64) -> Option<u64> {
        let list = self.versions.get(key)?;
        for &(ts, val) in list {
            if ts <= read_ts {
                return val;
            }
        }
        None
    }
}

fn read_lsm_at(levels: &Levels, key: &[u8], read_ts: u64) -> Option<u64> {
    let rv = point_read_value(&[], levels, key, Timestamp::new(read_ts)).unwrap()?;
    match rv {
        Some(RunValue::Owner(o)) => Some(o),
        None => None,
        Some(RunValue::Row(_)) => panic!("expected owner value in key tree"),
    }
}

fn verify_model_matches(levels: &Levels, model: &LsmModel, latest_ts: u64, pins: &VecDeque<u64>) {
    let mut check_ts: Vec<u64> = pins.iter().copied().collect();
    check_ts.push(latest_ts);
    for ts in check_ts {
        for k in 0..KEY_SPACE {
            let kb = key_bytes(k);
            let got = read_lsm_at(levels, &kb, ts);
            let want = model.visible_at(&kb, ts);
            assert_eq!(
                got, want,
                "LSM point_read mismatch for key={k} at read_ts={ts} (latest_ts={latest_ts})"
            );
        }
    }
    // Also verify every run's cursor reads cleanly in strict (key ASC, ts DESC) order.
    for lvl in 0..LEVELS {
        for run in levels.level(lvl) {
            let mut cursor = RunCursor::seek(run.clone(), Seek::First).unwrap();
            let mut prev: Option<(Vec<u8>, u64)> = None;
            while let Some(e) = cursor.entry() {
                if let Some((pk, pts)) = &prev {
                    assert!(
                        pk.as_slice() < e.key || (pk.as_slice() == e.key && *pts > e.ts.get()),
                        "run {:?} cursor order violated: prev=({pk:?}, {pts}) cur=({:?}, {})",
                        run.id(),
                        e.key,
                        e.ts.get()
                    );
                }
                prev = Some((e.key.to_vec(), e.ts.get()));
                cursor.advance().unwrap();
            }
        }
    }
}

fn run_lsm_sequence(ops: &[LsmOp]) {
    let mut vfs = SimVfs::new(0x1511_0001);
    let mut levels = Levels::empty(IDX, TABLE);
    let mut persisted_refs: Vec<Vec<RunRef>> = vec![Vec::new(); LEVELS];
    let mut model = LsmModel::default();
    let mut pending: Vec<(Vec<u8>, u64, Option<u64>)> = Vec::new();
    let mut pins: VecDeque<u64> = VecDeque::new();
    let mut next_ts = 1u64;
    let mut next_file_id = 10u64;

    let comp_cfg = CompactionConfig {
        l0_trigger: 2,
        level_base_bytes: 512,
        level_ratio: 2,
        run_target_bytes: 512,
        block_bytes: 128,
        l0_overlap_ratio: 1,
        ..CompactionConfig::default()
    };

    for op in ops {
        match *op {
            LsmOp::Put { key } => {
                let ts = next_ts;
                next_ts += 1;
                pending.push((key_bytes(key), ts, Some(u64::from(key))));
            }
            LsmOp::Delete { key } => {
                let ts = next_ts;
                next_ts += 1;
                pending.push((key_bytes(key), ts, None));
            }
            LsmOp::Flush => {
                if pending.is_empty() {
                    continue;
                }
                pending.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
                let id = FileId(next_file_id);
                next_file_id += 1;
                let mut w = RunWriter::new(
                    &vfs,
                    id,
                    IDX,
                    TABLE,
                    1,
                    RunOptions {
                        block_bytes: 128,
                        origin: Origin::Flush,
                        ..RunOptions::default()
                    },
                )
                .unwrap();
                for (key, ts, owner) in pending.drain(..) {
                    let encoded = owner.map(encode_owner_value);
                    w.push(
                        &key,
                        Timestamp::new(ts),
                        encoded.as_ref().map(<[u8; 8]>::as_slice),
                    )
                    .unwrap();
                    model.record(key, ts, owner);
                }
                let run_ref = w.finish().unwrap();
                vfs.sync_dir().unwrap();
                let handle = Arc::new(RunHandle::open(&vfs, &run_ref, IDX, TABLE).unwrap());
                let edit = LevelEdit {
                    removed: Vec::new(),
                    level: 0,
                    added: vec![run_ref.clone()],
                    deep: levels.deep_fingerprint(),
                };
                levels = apply_edit(&levels, &edit, vec![handle]);
                persisted_refs[0].insert(0, run_ref);
                verify_model_matches(&levels, &model, next_ts - 1, &pins);
            }
            LsmOp::Compact { keep_tombstones } => {
                let horizon = pins
                    .iter()
                    .copied()
                    .min()
                    .unwrap_or(next_ts.saturating_sub(1));
                let Some(mut plan) =
                    Picker::new().pick(&levels, Timestamp::new(horizon), &comp_cfg)
                else {
                    continue;
                };
                plan.keep_tombstones = keep_tombstones;
                let mut comp = Compaction::new(plan, &comp_cfg);
                while !comp.is_done() {
                    comp.step(&vfs, &mut || {
                        let id = FileId(next_file_id);
                        next_file_id += 1;
                        Ok(id)
                    })
                    .unwrap();
                }
                let out = comp.finish();
                vfs.sync_dir().unwrap();
                let added_handles: Vec<Arc<RunHandle>> = out
                    .edit
                    .added
                    .iter()
                    .map(|r| Arc::new(RunHandle::open(&vfs, r, IDX, TABLE).unwrap()))
                    .collect();
                levels = apply_edit(&levels, &out.edit, added_handles);
                for &(lvl, id) in &out.edit.removed {
                    persisted_refs[lvl].retain(|r| r.file.id != id);
                }
                if out.edit.level == 0 {
                    for r in out.edit.added.into_iter().rev() {
                        persisted_refs[0].insert(0, r);
                    }
                } else {
                    persisted_refs[out.edit.level].extend(out.edit.added);
                    persisted_refs[out.edit.level].sort_by(|a, b| a.min_key.cmp(&b.min_key));
                }
                verify_model_matches(&levels, &model, next_ts - 1, &pins);
            }
            LsmOp::PinSnapshot => {
                // Only pin after flushed state so the pin matches durable LSM state.
                if pending.is_empty() && next_ts > 1 && pins.len() < 4 {
                    pins.push_back(next_ts - 1);
                }
            }
            LsmOp::ReleaseOldestPin => {
                pins.pop_front();
            }
            LsmOp::CrashReopen { crash_seed } => {
                // Drop any unflushed in-memory writes (they were never synced) and simulate power
                // loss on `SimVfs`, then reopen every persisted `RunRef` from disk.
                pending.clear();
                vfs = vfs.crash(crash_seed);
                let reopened_vecs: Vec<Vec<Arc<RunHandle>>> = persisted_refs
                    .iter()
                    .map(|lvl| {
                        lvl.iter()
                            .map(|r| Arc::new(RunHandle::open(&vfs, r, IDX, TABLE).unwrap()))
                            .collect()
                    })
                    .collect();
                levels = Levels::new(IDX, TABLE, reopened_vecs).unwrap();
                verify_model_matches(&levels, &model, next_ts.saturating_sub(1), &pins);
            }
        }
    }
}

proptest! {
    #![proptest_config(rizzdb_seed::proptest_config())]

    #[test]
    fn stateful_lsm_sequence_matches_mvcc_model_across_compaction_and_crash(
        ops in proptest::collection::vec(lsm_op_strategy(), 1..40),
    ) {
        run_lsm_sequence(&ops);
    }
}
