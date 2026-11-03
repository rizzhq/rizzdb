//! The block cache's charge (the decoded heap bytes computed at decode) matches the decoded size
//! of a block within ±50 % (Phase 13b spec, "Block cache"), measured with a counting allocator,
//! for row-tree blocks of typical, wide all-NULL, bool and short-text rows and key-tree blocks of
//! text and integer keys (review of 13b items 2–3: twice the encoded length was ~4× low for the
//! wide, bool and short-text rows).

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::alloc::System;

use nexdb_core::{Row, TableId, Timestamp, Value};
use nexdb_log::SimVfs;
use nexdb_log::files::FileId;
use nexdb_lsm::cache::charge;
use nexdb_lsm::key::{encode_pk, row_key};
use nexdb_lsm::run::{encode_owner_value, encode_row_value};
use nexdb_lsm::{RunHandle, RunOptions, RunWriter, Tree};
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
    let ints: Vec<_> = (0..2_000i64)
        .map(|n| {
            (
                encode_pk(&Value::Int64(n)),
                Some(encode_owner_value(n as u64).to_vec()),
            )
        })
        .collect();
    check("int keys", &measure(Tree::Keys, &ints));
    let texts: Vec<_> = (0..2_000u64)
        .map(|n| {
            let key = encode_pk(&Value::text(&format!("user-{n:08}@example.org")));
            (key, (n % 5 != 0).then(|| encode_owner_value(n).to_vec()))
        })
        .collect();
    check("text keys", &measure(Tree::Keys, &texts));
}
