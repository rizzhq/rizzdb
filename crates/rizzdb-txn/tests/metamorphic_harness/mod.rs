//! Configuration-permutation metamorphic storage harness (`ADR-0011`).
//!
//! Generates one deterministic sequence of engine operations (table & index creation, small and
//! wide out-of-row `.blb` writes, multi-row chunked transactions, updates, deletes, MVCC snapshot
//! pins/reads, checkpoints, maintenance/compaction, clean reopens, optional `SimVfs::crash`
//! recovery, point reads, full scans, ordered-index range scans, and bitmap scans), executes that
//! exact sequence across `N` randomized `EngineConfig` permutations, and asserts an identical
//! observable transcript at every single step.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::collections::{BTreeMap, VecDeque};
use std::ops::Bound;
use std::sync::Arc;

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use rizzdb_core::{
    ColumnDef, ColumnId, DataType, IndexColumn, IndexId, KeyRange, MemoryShares, Row,
    TableDefInput, TableId, Value,
};
use rizzdb_log::{DurableConfig, SimVfs};
use rizzdb_txn::{
    BitmapScan, Durability, Engine, EngineConfig, FacetSelect, LsmConfig, Maintenance, RowStorage,
    Txn,
};

const KEY_SPACE: i64 = 32;
const CAT_SPACE: i64 = 6;

#[derive(Clone, Debug)]
enum MetaOp {
    Upsert {
        key: i64,
        cat: i64,
        score: i64,
        wide: bool,
        null_body: bool,
        tag: u16,
    },
    Delete {
        key: i64,
    },
    MultiRowBatch {
        start: i64,
        len: usize,
        tag: u16,
    },
    PinSnapshot,
    ReadPinnedSnapshot,
    DropOldestSnapshot,
    PointGet {
        key: i64,
    },
    FullScan,
    OrderedRange {
        lo: i64,
        hi: i64,
    },
    BitmapLookup {
        cat: i64,
    },
    Checkpoint,
    Maintain,
    CleanReopen,
    CrashReopen {
        crash_seed: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Observed {
    Point(Option<Vec<Value>>),
    Rows(BTreeMap<i64, Vec<Value>>),
    OrderedKeys(Vec<(i64, i64)>),
    BitmapKeys(Vec<i64>),
    Snapshot(Option<BTreeMap<i64, Vec<Value>>>),
}

#[derive(Clone, Debug)]
struct ConfigSummary {
    description: String,
    config: EngineConfig,
    durability: Durability,
}

fn table_def() -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("docs"),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "cat".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "score".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "body".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn generate_ops(rng: &mut StdRng, len: usize, allow_crash: bool) -> Vec<MetaOp> {
    let mut ops = Vec::with_capacity(len + 5);
    for step in 0..len {
        let roll = rng.random_range(0..100);
        let op = match roll {
            0..=27 => MetaOp::Upsert {
                key: rng.random_range(0..KEY_SPACE),
                cat: rng.random_range(0..CAT_SPACE),
                score: rng.random_range(-50..=50),
                wide: rng.random_bool(0.45),
                null_body: rng.random_bool(0.15),
                tag: step as u16,
            },
            28..=37 => MetaOp::Delete {
                key: rng.random_range(0..KEY_SPACE),
            },
            38..=45 => MetaOp::MultiRowBatch {
                start: rng.random_range(0..KEY_SPACE),
                len: rng.random_range(3..=7),
                tag: step as u16,
            },
            46..=51 => MetaOp::PinSnapshot,
            52..=57 => MetaOp::ReadPinnedSnapshot,
            58..=61 => MetaOp::DropOldestSnapshot,
            62..=68 => MetaOp::PointGet {
                key: rng.random_range(0..KEY_SPACE),
            },
            69..=73 => MetaOp::FullScan,
            74..=79 => {
                let a = rng.random_range(-50..=50);
                let b = rng.random_range(-50..=50);
                MetaOp::OrderedRange {
                    lo: a.min(b),
                    hi: a.max(b),
                }
            }
            80..=85 => MetaOp::BitmapLookup {
                cat: rng.random_range(0..CAT_SPACE),
            },
            86..=89 => MetaOp::Checkpoint,
            90..=94 => MetaOp::Maintain,
            95..=97 => MetaOp::CleanReopen,
            _ if allow_crash => MetaOp::CrashReopen {
                crash_seed: rng.random(),
            },
            _ => MetaOp::CleanReopen,
        };
        ops.push(op);
    }
    ops.push(MetaOp::Checkpoint);
    ops.push(MetaOp::CleanReopen);
    ops.push(MetaOp::FullScan);
    ops.push(MetaOp::OrderedRange { lo: -50, hi: 50 });
    ops.push(MetaOp::BitmapLookup { cat: 0 });
    ops
}

fn random_config(rng: &mut StdRng, allow_async: bool) -> ConfigSummary {
    let storage = if rng.random_bool(0.5) {
        RowStorage::Lsm
    } else {
        RowStorage::Column
    };
    let memtable_bytes = [2 << 10, 4 << 10, 16 << 10, 64 << 10][rng.random_range(0..4)];
    let block_bytes = [256, 512, 1024, 4096][rng.random_range(0..4)];
    let run_target_bytes = [4 << 10, 16 << 10, 64 << 10][rng.random_range(0..3)];
    let level_base_bytes = [8 << 10, 32 << 10, 128 << 10][rng.random_range(0..3)];
    let l0_trigger = [1, 2, 4][rng.random_range(0..3)];
    let l0_overlap_ratio = [1, 2, 4][rng.random_range(0..3)];
    let bloom_bits_per_key = [0, 4, 10][rng.random_range(0..3)];
    let block_cache = rng.random_bool(0.6);
    let scan_chunks = rng.random_bool(0.6);
    let row_cache_bytes = [0, 4 << 10, 1 << 20][rng.random_range(0..3)];
    let max_open_runs = [2, 4, 8, 64][rng.random_range(0..4)];
    let manifest_roll_min = [1 << 10, 4 << 10, 64 << 10][rng.random_range(0..3)];
    let group_entries = [[8, 32], [16, 64], [64, 256]][rng.random_range(0..3)];
    let group_bytes = [[512, 2048], [1024, 4096], [4096, 16384]][rng.random_range(0..3)];
    let cluster_bytes = [0, 4 << 10, 16 << 10][rng.random_range(0..3)];
    let inline_value_threshold = [24, 96, 4096][rng.random_range(0..3)];
    let write_set_spill_bytes = [256, 1024, 4 << 20][rng.random_range(0..3)];
    let stream_batch_rows = [4, 16, 128, 4096][rng.random_range(0..4)];
    let segment_size = [512, 2048, 65536][rng.random_range(0..3)];
    let durability = if allow_async && rng.random_bool(0.4) {
        Durability::Async
    } else {
        Durability::Sync
    };
    let memory_budget = [2 << 20, 8 << 20, 32 << 20][rng.random_range(0..3)];
    let memory_shares = if rng.random_bool(0.5) {
        None
    } else {
        Some(MemoryShares::from_budget(memory_budget))
    };

    let mut lsm = LsmConfig {
        memory_budget,
        block_bytes,
        bloom_bits_per_key,
        run_target_bytes,
        level_base_bytes,
        l0_trigger,
        l0_overlap_ratio,
        block_cache,
        scan_chunks,
        group_entries,
        group_bytes,
        max_group_entries: group_entries[1].max(128),
        max_group_bytes: group_bytes[1].max(16 << 10),
        cluster_bytes,
        backfill_buffer_bytes: 4 << 10,
        manifest_roll_min,
        row_cache_bytes,
        max_open_runs,
        ..LsmConfig::tiny()
    }
    .with_memtable_bytes(memtable_bytes);
    if !block_cache {
        lsm.row_cache_bytes = 0;
    }

    let config = EngineConfig {
        row_storage: storage,
        durable: DurableConfig {
            segment_size,
            preallocate: false,
            ..DurableConfig::default()
        },
        lsm,
        memory_shares,
        inline_value_threshold,
        write_set_spill_bytes,
        stream_batch_rows,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };

    let description = format!(
        "storage={storage:?} mem={memtable_bytes} blk={block_bytes} run={run_target_bytes} l0={l0_trigger} bloom={bloom_bits_per_key} bc={block_cache} sc={scan_chunks} rc={row_cache_bytes} open={max_open_runs} blob_thr={inline_value_threshold} spill={write_set_spill_bytes} batch={stream_batch_rows} seg={segment_size} sync={durability:?}"
    );
    ConfigSummary {
        description,
        config,
        durability,
    }
}

fn canonical_rows(rows: Vec<(rizzdb_core::RowId, Row)>) -> BTreeMap<i64, Vec<Value>> {
    let mut out = BTreeMap::new();
    for (_, r) in rows {
        let Value::Int64(k) = r.values()[0] else {
            panic!("expected Int64 key");
        };
        out.insert(k, r.values().to_vec());
    }
    out
}

fn drain_maintenance(engine: &Engine) {
    for _ in 0..8 {
        let step = engine.maintain();
        let st = engine.maintain_storage();
        if matches!(step, rizzdb_txn::Step::Idle) && !st {
            break;
        }
    }
}

fn wait_indexes_readable(engine: &Engine, ord_idx: IndexId, bm_idx: IndexId) {
    for _ in 0..64 {
        let ro = engine.begin_read_only();
        if ro.index_readable(ord_idx) && ro.index_readable(bm_idx) {
            return;
        }
        drop(ro);
        engine.maintain();
        engine.maintain_storage();
    }
}

#[derive(Clone, Copy)]
struct SchemaIds {
    table: TableId,
    ord_idx: IndexId,
    bm_idx: IndexId,
}

fn run_epoch(
    engine: &Engine,
    ids: SchemaIds,
    durability: Durability,
    ops: &[MetaOp],
    start_idx: usize,
    transcript: &mut Vec<(usize, Observed)>,
) -> Option<(usize, Option<u64>)> {
    let SchemaIds {
        table,
        ord_idx,
        bm_idx,
    } = ids;
    let mut pins: VecDeque<Txn<'_>> = VecDeque::new();
    for (offset, op) in ops[start_idx..].iter().enumerate() {
        let step = start_idx + offset;
        match op {
            MetaOp::Upsert {
                key,
                cat,
                score,
                wide,
                null_body,
                tag,
            } => {
                let body = if *null_body {
                    Value::Null
                } else if *wide {
                    Value::text(&format!("w-{tag:04}-{key}-{}", "m".repeat(160)))
                } else {
                    Value::text(&format!("s-{tag:04}-{key}"))
                };
                let row = Row::new(vec![
                    Value::Int64(*key),
                    Value::Int64(*cat),
                    Value::Int64(*score),
                    body,
                ]);
                let mut tx = engine.begin();
                tx.set_durability(durability);
                if let Some((id, _)) = tx.get_by_pk(table, &[Value::Int64(*key)]).unwrap() {
                    tx.update(table, id, row).unwrap();
                } else {
                    tx.insert(table, row).unwrap();
                }
                tx.commit().unwrap();
            }
            MetaOp::Delete { key } => {
                let mut tx = engine.begin();
                tx.set_durability(durability);
                if let Some((id, _)) = tx.get_by_pk(table, &[Value::Int64(*key)]).unwrap() {
                    tx.delete(table, id).unwrap();
                    tx.commit().unwrap();
                } else {
                    tx.abort();
                }
            }
            MetaOp::MultiRowBatch { start, len, tag } => {
                let mut tx = engine.begin();
                tx.set_durability(durability);
                for d in 0..*len {
                    let key = (*start + d as i64) % KEY_SPACE;
                    let row = Row::new(vec![
                        Value::Int64(key),
                        Value::Int64(key % CAT_SPACE),
                        Value::Int64((key * 3) % 50),
                        Value::text(&format!("b-{tag:04}-{key}-{}", "p".repeat(140))),
                    ]);
                    if let Some((id, _)) = tx.get_by_pk(table, &[Value::Int64(key)]).unwrap() {
                        tx.update(table, id, row).unwrap();
                    } else {
                        tx.insert(table, row).unwrap();
                    }
                }
                tx.commit().unwrap();
            }
            MetaOp::PinSnapshot => {
                if pins.len() < 3 {
                    pins.push_back(engine.begin_read_only());
                }
            }
            MetaOp::ReadPinnedSnapshot => {
                let obs = pins
                    .front()
                    .map(|snap_tx| canonical_rows(snap_tx.scan(table).unwrap()));
                transcript.push((step, Observed::Snapshot(obs)));
            }
            MetaOp::DropOldestSnapshot => {
                pins.pop_front();
            }
            MetaOp::PointGet { key } => {
                let ro = engine.begin_read_only();
                let got = ro
                    .get_by_pk(table, &[Value::Int64(*key)])
                    .unwrap()
                    .map(|(_, r)| r.values().to_vec());
                transcript.push((step, Observed::Point(got)));
            }
            MetaOp::FullScan => {
                let ro = engine.begin_read_only();
                transcript.push((
                    step,
                    Observed::Rows(canonical_rows(ro.scan(table).unwrap())),
                ));
            }
            MetaOp::OrderedRange { lo, hi } => {
                wait_indexes_readable(engine, ord_idx, bm_idx);
                let ro = engine.begin_read_only();
                let def = ro.table_def(table).unwrap();
                let range = KeyRange::index(
                    &[IndexColumn::of(&def, ColumnId::new(2))],
                    &[],
                    Bound::Included(&Value::Int64(*lo)),
                    Bound::Included(&Value::Int64(*hi)),
                )
                .unwrap();
                let rows = ro.index_range(ord_idx, &range, None).unwrap();
                let mut pairs: Vec<(i64, i64)> = rows
                    .into_iter()
                    .map(|(_, r)| {
                        let Value::Int64(k) = r.values()[0] else {
                            panic!("expected Int64 key");
                        };
                        let Value::Int64(score) = r.values()[2] else {
                            panic!("expected Int64 score");
                        };
                        (score, k)
                    })
                    .collect();
                pairs.sort_unstable();
                transcript.push((step, Observed::OrderedKeys(pairs)));
            }
            MetaOp::BitmapLookup { cat } => {
                wait_indexes_readable(engine, ord_idx, bm_idx);
                let ro = engine.begin_read_only();
                let scan = BitmapScan {
                    table,
                    conds: vec![FacetSelect::new(bm_idx, 0, vec![Value::Int64(*cat)])],
                };
                let batch = ro.try_bitmap_scan(&scan, &[ColumnId::ZERO]).unwrap();
                let mut keys = Vec::with_capacity(batch.row_ids.len());
                for i in 0..batch.row_ids.len() {
                    let Value::Int64(k) = batch.columns[0].get(i) else {
                        panic!("expected Int64 key");
                    };
                    keys.push(k);
                }
                keys.sort_unstable();
                transcript.push((step, Observed::BitmapKeys(keys)));
            }
            MetaOp::Checkpoint => {
                engine.checkpoint().unwrap();
            }
            MetaOp::Maintain => {
                drain_maintenance(engine);
            }
            MetaOp::CleanReopen => {
                if durability == Durability::Async {
                    engine.sync().unwrap();
                }
                return Some((step + 1, None));
            }
            MetaOp::CrashReopen { crash_seed } => {
                return Some((step + 1, Some(*crash_seed)));
            }
        }
    }
    None
}

fn execute_sequence(summary: &ConfigSummary, ops: &[MetaOp]) -> Vec<(usize, Observed)> {
    let mut vfs = Arc::new(SimVfs::new(0xAE7A_0001));
    let mut engine = Engine::create(vfs.clone(), summary.config.clone()).unwrap();
    let (table, _) = engine.create_table(table_def()).unwrap();
    let (ord_idx, _) = engine
        .create_ordered_index("ix_docs_score", table, vec![ColumnId::new(2)], false)
        .unwrap();
    let (bm_idx, _) = engine
        .create_index("ix_docs_cat", table, ColumnId::new(1))
        .unwrap();
    wait_indexes_readable(&engine, ord_idx, bm_idx);

    let ids = SchemaIds {
        table,
        ord_idx,
        bm_idx,
    };
    let mut transcript = Vec::new();
    let mut pos = 0;
    while let Some((next_pos, crash_seed)) =
        run_epoch(&engine, ids, summary.durability, ops, pos, &mut transcript)
    {
        if let Some(seed) = crash_seed {
            let mode = match seed % 4 {
                0 => rizzdb_log::CrashMode::Kill9,
                1 => rizzdb_log::CrashMode::PowerLossDropUnsynced,
                2 => rizzdb_log::CrashMode::PowerLossTornPrefix,
                _ => rizzdb_log::CrashMode::PowerLossSparseSectors,
            };
            engine.abort_without_shutdown();
            drop(engine);
            vfs = Arc::new(vfs.crash_with(seed, mode));
        } else {
            drop(engine);
        }
        engine = Engine::open(vfs.clone(), summary.config.clone()).unwrap();
        wait_indexes_readable(&engine, ord_idx, bm_idx);
        pos = next_pos;
    }
    transcript
}

/// Runs one generated sequence across `config_count` randomized `EngineConfig` permutations and
/// asserts identical observable transcripts at every step.
pub fn run_metamorphic_seed(seed: u64, op_count: usize, config_count: usize, allow_crash: bool) {
    assert!(config_count >= 2);
    let mut rng = StdRng::seed_from_u64(seed ^ 0xAE7A_5EED);
    let ops = generate_ops(&mut rng, op_count, allow_crash);
    let allow_async = !allow_crash;

    let mut configs = Vec::with_capacity(config_count);
    for _ in 0..config_count {
        configs.push(random_config(&mut rng, allow_async));
    }
    configs[0].config.row_storage = RowStorage::Lsm;
    configs[1].config.row_storage = RowStorage::Column;

    let baseline = execute_sequence(&configs[0], &ops);
    for (idx, candidate) in configs.iter().enumerate().skip(1) {
        let got = execute_sequence(candidate, &ops);
        assert_eq!(
            got.len(),
            baseline.len(),
            "seed={seed}: transcript length diverged between config[0] ({}) and config[{idx}] ({})",
            configs[0].description,
            candidate.description
        );
        for ((step_a, obs_a), (step_b, obs_b)) in baseline.iter().zip(&got) {
            assert_eq!(
                (step_a, obs_a),
                (step_b, obs_b),
                "seed={seed}: metamorphic divergence at op step {step_a} ({:?})\n  config[0]: {}\n  config[{idx}]: {}",
                ops[*step_a],
                configs[0].description,
                candidate.description
            );
        }
    }
}
