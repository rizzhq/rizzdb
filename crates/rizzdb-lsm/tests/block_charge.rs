//! The block cache's charge (the decoded heap bytes computed at decode) matches the decoded size
//! of a block within ±50 %, measured with a counting allocator, for row-tree blocks of typical,
//! wide all-NULL, bool and short-text rows and key-tree blocks of text and integer keys (estimating
//! from twice the encoded length was ~4× low for the wide, bool and short-text rows).

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::alloc::System;

use rizzdb_core::{DataType, Key, Row, TableId, Timestamp, Value};
use rizzdb_log::SimVfs;
use rizzdb_log::files::FileId;
use rizzdb_lsm::cache::charge;
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::run::{encode_owner_value, encode_row_value};
use rizzdb_lsm::{RunHandle, RunOptions, RunWriter, Tree};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Writes `entries` as one run and returns, per full block, (live bytes of the decoded block,
/// charge).
fn measure(tree: Tree, entries: &[(Vec<u8>, Option<Vec<u8>>)]) -> Vec<(i64, u64)> {
    let vfs = SimVfs::new(1);
    let mut w = RunWriter::new(
        &vfs,
        FileId(1),
        tree,
        TableId::new(1),
        5,
        RunOptions::default(),
    )
    .unwrap();
    for (k, v) in entries {
        w.push(k, Timestamp::new(3), v.as_deref()).unwrap();
    }
    let run = w.finish().unwrap();
    let h = RunHandle::open(&vfs, &run, tree, TableId::new(1)).unwrap();
    // The last block may be small; measure the full ones.
    (0..h.block_count() - 1)
        .map(|i| {
            let bytes_region = Region::new(GLOBAL);
            let block = h.read_block(i).unwrap();
            // Row-tree values decode lazily; the charge is the upper bound with every value
            // decoded (and the raw bytes kept).
            for j in 0..block.len() {
                let _ = block.value(j).unwrap();
            }
            let s = bytes_region.change();
            // Live bytes after the decode (the read buffer is freed by then; reallocations are
            // included in both counters).
            let live = s.bytes_allocated as i64 - s.bytes_deallocated as i64;
            let c = charge(&block);
            drop(block);
            (live, c)
        })
        .collect()
}

fn check(name: &str, samples: &[(i64, u64)]) {
    assert!(samples.len() >= 3, "{name}: {} blocks", samples.len());
    let (live, c) = samples[0];
    println!("{name}: decoded/charge {:.2}", live as f64 / c as f64);
    for (live, c) in samples {
        let ratio = *live as f64 / *c as f64;
        assert!(
            (0.5..=1.5).contains(&ratio),
            "{name}: decoded {live} bytes, charge {c} (ratio {ratio:.2})"
        );
    }
}

#[test]
fn charge_estimates_the_decoded_size() {
    let rows: Vec<_> = (0..2_000u64)
        .map(|n| {
            let row = Row::new(vec![
                Value::Int64(n as i64),
                Value::text(&format!("customer name {:06}", n * 7)),
                Value::float(n as f64 / 3.0),
                Value::Bool(n % 2 == 0),
                Value::text(&"x".repeat((n % 40) as usize)),
            ]);
            (row_key(n).to_vec(), Some(encode_row_value(&row)))
        })
        .collect();
    check("rows", &measure(Tree::Rows, &rows));
    let row_tree = |f: &dyn Fn(u64) -> Vec<Value>| -> Vec<_> {
        (0..2_000u64)
            .map(|n| (row_key(n).to_vec(), Some(encode_row_value(&Row::new(f(n))))))
            .collect()
    };
    check(
        "wide all-NULL rows",
        &measure(Tree::Rows, &row_tree(&|_| vec![Value::Null; 64])),
    );
    check(
        "bool rows",
        &measure(
            Tree::Rows,
            &row_tree(&|n| (0..8).map(|c| Value::Bool((n >> c) & 1 == 1)).collect()),
        ),
    );
    check(
        "short-text rows",
        &measure(
            Tree::Rows,
            &row_tree(&|n| {
                (0..6)
                    .map(|c| Value::text(&format!("{}", (n + c) % 10)))
                    .collect()
            }),
        ),
    );
    let idx_tree = Tree::Index(rizzdb_core::IndexId::ZERO);
    let ints: Vec<_> = (0..2_000i64)
        .map(|n| {
            let mut key = Key::encode_typed(&[DataType::Int64], &[Value::Int64(n)])
                .unwrap()
                .as_bytes()
                .to_vec();
            key.extend_from_slice(&(n as u64).to_be_bytes());
            (key, Some(encode_owner_value(n as u64).to_vec()))
        })
        .collect();
    check("int keys", &measure(idx_tree, &ints));
    let texts: Vec<_> = (0..2_000u64)
        .map(|n| {
            let mut key = Key::encode_typed(
                &[DataType::Text],
                &[Value::text(&format!("user-{n:08}@example.org"))],
            )
            .unwrap()
            .as_bytes()
            .to_vec();
            key.extend_from_slice(&n.to_be_bytes());
            (key, (n % 5 != 0).then(|| encode_owner_value(n).to_vec()))
        })
        .collect();
    check("text keys", &measure(idx_tree, &texts));
}

/// A column block's fixed charge is an upper bound of what it holds once every row is
/// materialized, and not far above it (within 2× for typical rows).
#[test]
fn column_block_charge_bounds_the_materialized_size() {
    use rizzdb_core::DataType;
    use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
    let specs: std::sync::Arc<[ColumnSpec]> = [
        (DataType::Int64, false),
        (DataType::Text, true),
        (DataType::Float64, true),
        (DataType::Bool, true),
        (DataType::Text, true),
    ]
    .iter()
    .map(|(t, n)| ColumnSpec {
        data_type: *t,
        nullable: *n,
    })
    .collect();
    let vfs = SimVfs::new(1);
    // Use groups of at most 1 024 entries so the run holds several.
    let options = RunOptions {
        format: BlockFormat::Columns(specs.clone()),
        group_entries: 1_024,
        ..RunOptions::default()
    };
    let mut w = RunWriter::new(&vfs, FileId(1), Tree::Rows, TableId::new(1), 5, options).unwrap();
    for n in 0..3_000u64 {
        let row = Row::new(vec![
            Value::Int64(n as i64),
            Value::text(&format!("customer name {:06}", n * 7)),
            Value::float(n as f64 / 3.0),
            Value::Bool(n % 2 == 0),
            Value::text(["a", "bb", "ccc"][(n % 3) as usize]),
        ]);
        w.push(
            &row_key(n),
            Timestamp::new(3),
            Some(&encode_row_value(&row)),
        )
        .unwrap();
    }
    let run = w.finish().unwrap();
    let h = RunHandle::open_format(
        &vfs,
        &run,
        Tree::Rows,
        TableId::new(1),
        &BlockFormat::Columns(specs),
    )
    .unwrap();
    assert!(h.block_count() >= 3);
    for i in 0..h.block_count() - 1 {
        let region = Region::new(GLOBAL);
        let block = h.read_block(i).unwrap();
        for j in 0..block.len() {
            let _ = block.value(j);
        }
        let s = region.change();
        let live = s.bytes_allocated as i64 - s.bytes_deallocated as i64;
        let c = charge(&block) as i64;
        println!("column block {i}: live {live}, charge {c}");
        assert!(live <= c, "block {i}: live {live} above the charge {c}");
        assert!(
            c <= 2 * live,
            "block {i}: charge {c} more than twice live {live}"
        );
        drop(block);
    }
}

/// A run of `n` rows of five slot types in groups of at most 1 024 entries (every tenth row
/// a newer version and every 50th a tombstone, so groups are not clean).
fn group_run(n: u64) -> (SimVfs, rizzdb_lsm::RunHandle) {
    group_run_of(n, 1_024)
}

/// [`group_run`] with groups of `group_entries`.
fn group_run_of(n: u64, group_entries: usize) -> (SimVfs, rizzdb_lsm::RunHandle) {
    use rizzdb_core::DataType;
    use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
    let specs: std::sync::Arc<[ColumnSpec]> = [
        (DataType::Int64, false),
        (DataType::Text, true),
        (DataType::Float64, true),
        (DataType::Bool, true),
        (DataType::Int64, true),
    ]
    .iter()
    .map(|(t, n)| ColumnSpec {
        data_type: *t,
        nullable: *n,
    })
    .collect();
    let vfs = SimVfs::new(1);
    let options = RunOptions {
        format: BlockFormat::Columns(specs.clone()),
        group_entries,
        group_bytes: rizzdb_lsm::run::DEFAULT_MAX_GROUP_BYTES,
        ..RunOptions::default()
    };
    let mut w = RunWriter::new(&vfs, FileId(1), Tree::Rows, TableId::new(1), 5, options).unwrap();
    let r = |n: u64| {
        Row::new(vec![
            Value::Int64(n as i64),
            Value::text(&format!("customer name {:06}", n * 7)),
            if n.is_multiple_of(7) {
                Value::Null
            } else {
                Value::float(n as f64 / 3.0)
            },
            Value::Bool(n.is_multiple_of(2)),
            Value::Int64((n % 1_000) as i64),
        ])
    };
    for n in 0..n {
        if n % 10 == 0 {
            w.push(
                &row_key(n),
                Timestamp::new(9),
                Some(&encode_row_value(&r(n + 1))),
            )
            .unwrap();
        }
        let v = (n % 50 != 0).then(|| encode_row_value(&r(n)));
        w.push(&row_key(n), Timestamp::new(3), v.as_deref())
            .unwrap();
    }
    let run = w.finish().unwrap();
    let h = RunHandle::open_format(
        &vfs,
        &run,
        Tree::Rows,
        TableId::new(1),
        &BlockFormat::Columns(specs),
    )
    .unwrap();
    (vfs, h)
}

/// A cached chunk's fixed charge matches what it holds, per variant (key arrays, kinds with
/// their rank, slots with their validity rank), within the `Arc` headers' bytes the charge
/// leaves out.
#[test]
#[cfg(debug_assertions)] // `read_chunk_unaccounted` exists in debug builds only
fn slow_chunk_charge_matches_its_allocation() {
    use rizzdb_lsm::group::ChunkId;
    // A deep group of 65 536 entries (plus versions): its ranks (4 bytes per 512) are about
    // 600 bytes, well above the slack.
    let (_vfs, h) = group_run_of(70_000, 65_536);
    let g = 0;
    let groups = h.groups().unwrap();
    assert!(groups[g].entries >= 65_536 && !groups[g].clean);
    assert!(!groups[g].clean);
    let mut ids = vec![ChunkId::Sequences, ChunkId::Timestamps, ChunkId::Kinds];
    ids.extend((0..5).map(ChunkId::Slot));
    for c in ids {
        let region = Region::new(GLOBAL);
        let chunk = std::sync::Arc::new(h.read_chunk_unaccounted(g, c).unwrap());
        let s = region.change();
        let live = s.bytes_allocated as i64 - s.bytes_deallocated as i64;
        let charge = chunk.charge() as i64;
        println!("{c:?}: live {live}, charge {charge}");
        // The two `Arc` headers (16 bytes each) and the allocator's rounding are not charged:
        // measured 32 to 36 bytes.
        assert!(
            (0..=48).contains(&(live - charge)),
            "{c:?}: live {live}, charge {charge}"
        );
        drop(chunk);
    }
}

/// Finding M1 (moved from A4, review of A3–A4 M3): a run cursor holds one decoded group at a
/// time: the live heap while it walks a run of many groups stays near one group's, far below
/// the run's. The cursor reads as a compaction does: by columns, building no row.
#[test]
fn slow_run_cursor_holds_one_group() {
    let (_vfs, h) = group_run(20_000);
    let h = std::sync::Arc::new(h);
    let groups = h.block_count();
    assert!(groups >= 15, "{groups} groups");
    let region = Region::new(GLOBAL);
    let one = h.read_block(1).unwrap();
    let s = region.change();
    let one_group = s.bytes_allocated as i64 - s.bytes_deallocated as i64;
    drop(one);
    let region = Region::new(GLOBAL);
    let mut c = rizzdb_lsm::RunCursor::seek_isolated(h.clone(), rizzdb_lsm::Seek::First).unwrap();
    let (mut peak, mut entries, mut sum) = (0i64, 0u64, 0i64);
    while let Some(e) = c.entry() {
        if let Some((cols, j)) = e.columns()
            && let rizzdb_core::ColumnVec::Int64(v) = cols[0].data()
        {
            sum += v[j];
        }
        entries += 1;
        c.advance().unwrap();
        let s = region.change();
        peak = peak.max(s.bytes_allocated as i64 - s.bytes_deallocated as i64);
    }
    assert_eq!(entries, h.props().entries);
    assert!(sum > 0);
    println!("one group {one_group} bytes, cursor peak {peak}, {groups} groups");
    // It drops a group before it reads the next: one group (and a little slack).
    assert!(
        peak <= one_group + one_group / 4,
        "cursor peak {peak} above one group of {one_group}"
    );
}

/// Review of A5 (3; spec "Row cursors over format 2": 17 bytes an entry): a row-read cursor
/// over cached chunks holds the group's row keys (8 bytes an entry) and reads the timestamps,
/// kinds and slots in place from the cache; with the chunks cached, its own heap is within
/// 17 bytes an entry.
#[test]
fn slow_row_read_cursor_holds_17_bytes_an_entry() {
    use rizzdb_lsm::group::ChunkId;
    let (_vfs, h) = group_run_of(70_000, 65_536);
    let cache = std::sync::Arc::new(rizzdb_lsm::BlockCache::new(
        256 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ));
    let h = std::sync::Arc::new(h.with_cache(cache));
    let m = h.groups().unwrap()[0].clone();
    let mut ids = vec![ChunkId::Sequences, ChunkId::Timestamps, ChunkId::Kinds];
    ids.extend((0..m.slots).map(ChunkId::Slot));
    for c in ids {
        h.chunk(0, c).unwrap();
    }
    let region = Region::new(GLOBAL);
    let c = rizzdb_lsm::RunCursor::seek(h.clone(), rizzdb_lsm::Seek::First).unwrap();
    let e = c.entry().unwrap();
    assert!(e.value().is_some());
    let s = region.change();
    let live = s.bytes_allocated as i64 - s.bytes_deallocated as i64;
    let per_entry = live as f64 / f64::from(m.entries);
    println!(
        "row-read cursor: {live} bytes for {} entries ({per_entry:.2} an entry)",
        m.entries
    );
    assert!(per_entry <= 17.0, "{per_entry:.2} bytes an entry");
    drop(c);
}
