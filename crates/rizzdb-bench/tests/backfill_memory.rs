//! Bounded memory for ordered-index backfill: the backfill of an ordered index holds at most its
//! sort buffer plus 8 MiB of heap above the engine's level just before the build starts, with the
//! block cache disabled (its fill is not counted). The counting allocator of `rizzdb-memory`
//! (docs/internals/memory-and-io.md) keeps the exact peak. One thread and no executor: every allocation counted is
//! the build's (and its flushing checkpoint's). 1 M rows in release builds, 150 000 in debug
//! (the bound does not depend on the row count once the buffer spills: 150 000 entries are
//! about 6 MiB).

#![allow(clippy::unwrap_used)]
#![allow(clippy::disallowed_methods)] // a real directory, like the harness

use std::sync::Arc;
use std::time::Duration;

use rizzdb_bench::peak::CountingAlloc;
use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

const BUFFER: usize = 4 << 20;

#[test]
fn a_backfill_stays_within_its_buffer_plus_8_mib() {
    let rows: i64 = if cfg!(debug_assertions) {
        150_000
    } else {
        1_000_000
    };
    // Files on disk: an in-memory `SimVfs` would count the runs' bytes as heap.
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("backfill_memory");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let vfs = rizzdb_log::StdVfs::new(&dir).unwrap();
    let e = Engine::create(
        Arc::new(vfs),
        EngineConfig {
            row_storage: RowStorage::Lsm,
            lsm: LsmConfig {
                block_cache: false,
                backfill_buffer_bytes: BUFFER,
                ..LsmConfig::standard()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let c = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: vec![c("k"), c("v")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    for start in (0..rows).step_by(10_000) {
        let mut tx = e.begin();
        for k in start..(start + 10_000).min(rows) {
            // Values in a scattered order, so the sort buffer's runs interleave.
            tx.insert(
                t,
                Row::new(vec![Value::Int64(k), Value::Int64((k * 7_919) % rows)]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    e.checkpoint_flushing().unwrap();
    let before = GLOBAL.live();
    GLOBAL.reset_peak();
    let (i, _) = e
        .create_ordered_index("t_v", t, vec![ColumnId::new(1)], false)
        .unwrap();
    e.wait_index_ready(i, Duration::from_secs(600)).unwrap();
    let transient = GLOBAL.peak().saturating_sub(before);
    eprintln!(
        "backfill of {rows} rows: peak {} KiB above the level before the build",
        transient >> 10
    );
    assert!(
        transient <= BUFFER + (8 << 20),
        "the backfill held {transient} bytes above its start, more than buffer + 8 MiB"
    );
    // Every row has its entry.
    let all = rizzdb_core::KeyRange::index(
        &[rizzdb_core::IndexColumn {
            data_type: DataType::Int64,
            nullable: false,
            desc: false,
        }],
        &[],
        std::ops::Bound::Unbounded,
        std::ops::Bound::Unbounded,
    )
    .unwrap();
    let n = e
        .begin_read_only()
        .index_entries(i, &all, None)
        .unwrap()
        .len();
    assert_eq!(n, usize::try_from(rows).unwrap());
}
