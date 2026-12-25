//! The batched column gather (`multi_point_read_columns`) equals the per-key projected read
//! across L0, deeper levels split into runs, runs without groups, narrower rows, versions,
//! tombstones and snapshots.
#![allow(clippy::unwrap_used)]
use std::collections::BTreeMap;
use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{DataType, Row, TableId, Timestamp, Value};
use rizzdb_log::SimVfs;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::RunRef;
use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::run::encode_row_value;
use rizzdb_lsm::{
    BlockCache, Levels, RunHandle, RunOptions, RunValue, RunWriter, Tree, multi_point_read_columns,
    multi_point_read_projected,
};

const TABLE: TableId = TableId::new(7);
type Entry = (u64, u64, Option<Row>);

fn specs() -> Arc<[ColumnSpec]> {
    vec![
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: false,
        },
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: true,
        },
        ColumnSpec {
            data_type: DataType::Text,
            nullable: true,
        },
    ]
    .into()
}
fn types() -> Vec<DataType> {
    vec![DataType::Int64, DataType::Int64, DataType::Text]
}

fn row(n: u64, width: usize) -> Row {
    let n = i64::try_from(n).unwrap();
    let mut v = vec![
        Value::Int64(n),
        if n % 5 == 0 {
            Value::Null
        } else {
            Value::Int64(n % 11)
        },
        Value::text(&format!("pad {n}")),
    ];
    v.truncate(width);
    Row::new(v)
}

fn write(vfs: &SimVfs, id: u64, entries: &[Entry], target: usize, grouped: bool) -> Arc<RunHandle> {
    let format = if grouped {
        BlockFormat::Columns(specs())
    } else {
        BlockFormat::Entries
    };
    let o = RunOptions {
        format: format.clone(),
        group_entries: target,
        group_bytes: 1 << 20,
        max_group_entries: target,
        ..RunOptions::default()
    };
    let mut w = RunWriter::new(vfs, FileId(id), Tree::Rows, TABLE, 3, o).unwrap();
    for (s, t, r) in entries {
        let v = r.as_ref().map(encode_row_value);
        w.push(&row_key(*s), Timestamp::new(*t), v.as_deref())
            .unwrap();
    }
    let run: RunRef = w.finish().unwrap();
    Arc::new(
        RunHandle::open_format(vfs, &run, Tree::Rows, TABLE, &format)
            .unwrap()
            .with_cache(Arc::new(BlockCache::new(
                64 << 20,
                rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
            ))),
    )
}

fn sorted(raw: Vec<Entry>) -> Vec<Entry> {
    let map: BTreeMap<(u64, std::cmp::Reverse<u64>), Option<Row>> = raw
        .into_iter()
        .map(|(s, t, r)| ((s, std::cmp::Reverse(t)), r))
        .collect();
    map.into_iter().map(|((s, t), r)| (s, t.0, r)).collect()
}

/// (seq, ts offset within band, put?, multiple versions?)
fn source() -> impl Strategy<Value = Vec<(u64, u64, bool, u8)>> {
    (
        proptest::collection::vec(
            (0u64..200, 0u64..50, prop::bool::weighted(0.85), 0u8..4),
            0..15,
        ),
        proptest::collection::vec((0u64..200, 1u64..60, 0u64..50), 0..3),
    )
        .prop_map(|(mut v, ranges)| {
            for (a, n, t) in ranges {
                for s in a..(a + n).min(200) {
                    v.push((s, t, true, 0));
                }
            }
            v
        })
}
static GATHERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]
    #[test]
    fn gather_equals_per_key(
        srcs in proptest::collection::vec(source(), 5),
        ungrouped in proptest::collection::vec(prop::bool::weighted(0.2), 5),
        narrow in proptest::collection::vec(prop::bool::weighted(0.2), 5),
        splits in proptest::collection::vec(1u64..199, 0..3),
        ids in proptest::collection::btree_set(0u64..210, 0..120),
        at in prop_oneof![0u64..600, Just(700u64)],
        target in prop_oneof![Just(2usize), Just(4), Just(16)],
        slot_sets in Just(vec![vec![0usize, 1, 2], vec![2, 0], vec![1], vec![], vec![0, 0], vec![2, 5]]),
    ) {
        let vfs = SimVfs::new(1);
        let mut id = 1;
        // Sources 0,1: level 0 (band 500.., 400..); 2: level 1 (300..); 3: level 2 (200..); 4: level 3 (100..)
        let bands = [500u64, 400, 300, 200, 100];
        let mut l: Vec<Vec<Arc<RunHandle>>> = vec![Vec::new(); rizzdb_lsm::LEVELS];
        for (i, src) in srcs.iter().enumerate() {
            let width = if narrow[i] { 2 } else { 3 };
            let mut raw = Vec::new();
            for &(s, t, p, vers) in src {
                for v in 0..=u64::from(vers % 2) {
                    let ts = bands[i] + t + v * 50 % 99;
                    raw.push((s, ts.min(bands[i] + 99), if p { Some(row(s * 7 + ts, width)) } else { None }));
                }
            }
            let entries = sorted(raw);
            if entries.is_empty() { continue; }
            let level = match i { 0 | 1 => 0, 2 => 1, 3 => 2, _ => 3 };
            if level == 0 {
                l[0].push(write(&vfs, id, &entries, target, !ungrouped[i]));
                id += 1;
            } else {
                // split into disjoint runs by seq
                let mut cuts: Vec<u64> = splits.clone();
                cuts.sort_unstable(); cuts.dedup();
                let mut lo = 0u64;
                for hi in cuts.into_iter().chain([u64::MAX]) {
                    let part: Vec<Entry> = entries.iter().filter(|(s, ..)| *s >= lo && *s < hi).cloned().collect();
                    if !part.is_empty() {
                        l[level].push(write(&vfs, id, &part, target, !ungrouped[i]));
                        id += 1;
                    }
                    lo = hi;
                }
            }
        }
        let levels = Levels::new(Tree::Rows, TABLE, l).unwrap();
        let seqs: Vec<u64> = ids.into_iter().collect();
        let keys: Vec<[u8; 8]> = seqs.iter().map(|s| row_key(*s)).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        let at = Timestamp::new(at);
        for slots in &slot_sets {
            let ty: Vec<DataType> = slots.iter().map(|c| types().get(*c).copied().unwrap_or(DataType::Int64)).collect();
            let mut want = Vec::new();
            multi_point_read_projected(&[], &levels, &refs, at, Some(slots), &mut want).unwrap();
            let got = multi_point_read_columns(&[], &levels, &seqs, at, slots, &ty).unwrap();
            prop_assert_eq!(got.gathered.len(), seqs.len());
            let mut next = 0usize;
            let mut read = got.read.iter().peekable();
            for (k, w) in want.iter().enumerate() {
                let w_vals: Option<Option<Vec<Option<Value>>>> = w.as_ref().map(|(_, v)| v.as_ref().map(|v| match v {
                    RunValue::Row(r) => slots.iter().map(|c| r.values().get(*c).cloned()).collect(),
                    RunValue::Owner(_) => unreachable!(),
                }));
                let g_vals: Option<Option<Vec<Option<Value>>>> = if got.gathered[k] {
                    let v = got.columns.iter().map(|c| Some(c.get(next))).collect();
                    next += 1;
                    Some(Some(v))
                } else if let Some((_, _, v)) = read.next_if(|(j, ..)| *j == k) {
                    Some(v.as_ref().map(|v| match v {
                        RunValue::Row(r) => slots.iter().map(|c| r.values().get(*c).cloned()).collect(),
                        RunValue::Owner(_) => unreachable!(),
                    }))
                } else { None };
                prop_assert_eq!(&g_vals, &w_vals, "seq {} slots {:?} at {:?}", seqs[k], slots, at);
            }
            prop_assert!(read.next().is_none());
            GATHERED.fetch_add(next as u64, std::sync::atomic::Ordering::Relaxed);
            TOTAL.fetch_add(seqs.len() as u64, std::sync::atomic::Ordering::Relaxed);
            if std::env::var("A10C_PRINT").is_ok() { eprintln!("gathered {} of {}", GATHERED.load(std::sync::atomic::Ordering::Relaxed), TOTAL.load(std::sync::atomic::Ordering::Relaxed)); }
            for c in &got.columns { prop_assert_eq!(c.len(), next); }
        }
    }
}
