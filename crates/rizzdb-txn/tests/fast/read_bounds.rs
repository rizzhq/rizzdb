//! Whole-range reads poll cooperative cancellation between chunks and charge the buffers they
//! fill to the running query's memory pool (`rizzdb_core::ReadBudget`), refunding them when
//! they return: primary-key ranges (rows and projected columns), ordered-index ranges (all
//! entries and a first-`n` read whose tie group spans the range), and the projected row fetch.

#![allow(clippy::unwrap_used)]

use std::cell::Cell;
use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexId, KeyRange, Result, Row, TableDefInput, TableId,
    Value,
};
use rizzdb_log::SimVfs;
use rizzdb_txn::{Engine, EngineConfig, IndexKeep, RowStorage, TestHooks, Txn};

const ROWS: i64 = 3_000;

fn engine(name: &str, storage: RowStorage, column: bool) -> (Engine, TableId, IndexId) {
    let cfg = EngineConfig {
        row_storage: storage,
        column_primary_tables: if column {
            vec![name.to_owned()]
        } else {
            Vec::new()
        },
        test: TestHooks {
            work_batch: 64,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(7)), cfg).unwrap();
    let c = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: name.to_owned(),
            columns: vec![
                c("id", DataType::Int64),
                c("cat", DataType::Int64),
                c("pad", DataType::Text),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (ix, _) = e
        .create_ordered_index("by_cat", t, vec![ColumnId::new(1)], false)
        .unwrap();
    let pad = "p".repeat(100);
    let mut tx = e.begin();
    for id in 1..=ROWS {
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::Int64(id % 2),
                Value::text(&pad),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    e.wait_index_ready(ix, std::time::Duration::from_secs(10))
        .unwrap();
    (e, t, ix)
}

fn cases() -> Vec<(&'static str, RowStorage, bool)> {
    vec![
        ("reference", RowStorage::Reference, false),
        ("lsm", RowStorage::Lsm, false),
        ("column", RowStorage::Lsm, true),
    ]
}

type Read = (&'static str, fn(&Txn, TableId, IndexId) -> Result<usize>);

const COLS: [ColumnId; 2] = [ColumnId::new(0), ColumnId::new(2)];

/// Every whole-range read of the test, by name.
const READS: [Read; 5] = [
    ("scan_range", |tx, t, _| {
        tx.scan_range(t, &KeyRange::all()).map(|r| r.len())
    }),
    ("scan_range_columns", |tx, t, _| {
        tx.scan_range_columns(t, &KeyRange::all(), &COLS)
            .map(|b| b.len())
    }),
    ("index_range_keep_columns(All)", |tx, _, ix| {
        tx.index_range_keep_columns(ix, &KeyRange::all(), &IndexKeep::All, &COLS)
            .map(|b| b.len())
    }),
    ("index_range_keep(First, tie)", |tx, _, ix| {
        tx.index_range_keep(ix, &KeyRange::all(), &IndexKeep::First { n: 1, tie: 0..1 })
            .map(|r| r.len())
    }),
    ("index_range_keep_columns(First, tie)", |tx, _, ix| {
        tx.index_range_keep_columns(
            ix,
            &KeyRange::all(),
            &IndexKeep::First { n: 1, tie: 0..1 },
            &COLS,
        )
        .map(|b| b.len())
    }),
];

thread_local! {
    static POLLS_LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    static HELD: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
    static CAP: Cell<usize> = const { Cell::new(usize::MAX) };
    static TRY_CAP: Cell<usize> = const { Cell::new(usize::MAX) };
}

fn cancel_after_polls() -> Result<()> {
    POLLS_LEFT.with(|p| {
        let left = p.get();
        if left == 0 {
            return Err(Error::QueryCancelled {
                reason: "test".to_owned(),
            });
        }
        p.set(left - 1);
        Ok(())
    })
}

#[test]
fn whole_range_reads_poll_cancellation_between_chunks() {
    for (name, storage, column) in cases() {
        let (e, t, ix) = engine("items", storage, column);
        let tx = e.begin_read_only();
        for (read, run) in READS {
            assert_eq!(
                run(&tx, t, ix).unwrap(),
                expected_len(read),
                "{name} {read}"
            );
            POLLS_LEFT.with(|p| p.set(4));
            let prev = rizzdb_core::set_query_cancel_hook(Some(cancel_after_polls));
            let out = run(&tx, t, ix);
            rizzdb_core::set_query_cancel_hook(prev);
            assert!(
                matches!(out, Err(Error::QueryCancelled { .. })),
                "{name} {read}: a read of {ROWS} rows in chunks of 64 polls cancellation \
                 between chunks, got {out:?}"
            );
        }
    }
}

fn expected_len(read: &str) -> usize {
    if read.contains("First") {
        // The first entry ties with every entry of its category.
        usize::try_from(ROWS / 2).unwrap()
    } else {
        usize::try_from(ROWS).unwrap()
    }
}

fn reserve(bytes: usize) -> Result<usize> {
    let held = HELD.with(|h| h.get()) + bytes;
    let cap = CAP.with(Cell::get);
    if held > cap {
        return Err(Error::MemoryBudgetExceeded {
            used: held,
            budget: cap,
        });
    }
    HELD.with(|h| h.set(held));
    PEAK.with(|p| p.set(p.get().max(held)));
    Ok(bytes)
}

fn try_reserve(bytes: usize) -> Option<usize> {
    if HELD.with(Cell::get) + bytes > TRY_CAP.with(Cell::get) {
        return None;
    }
    reserve(bytes).ok()
}

fn release(bytes: usize) {
    HELD.with(|h| h.set(h.get() - bytes));
}

#[test]
fn whole_range_reads_charge_the_query_pool_and_refund_on_return() {
    rizzdb_core::query_memory::install_query_memory_hooks(rizzdb_core::QueryMemoryHooks {
        reserve,
        try_reserve,
        release,
    });
    for (name, storage, column) in cases() {
        let (e, t, ix) = engine("items", storage, column);
        let tx = e.begin_read_only();
        for (read, run) in READS {
            // Unbounded: the read charges while it fills its buffer and refunds on return.
            CAP.with(|c| c.set(usize::MAX));
            PEAK.with(|p| p.set(0));
            assert_eq!(
                run(&tx, t, ix).unwrap(),
                expected_len(read),
                "{name} {read}"
            );
            assert_eq!(HELD.with(Cell::get), 0, "{name} {read}: refunded on return");
            assert!(PEAK.with(Cell::get) > 64 * 1024, "{name} {read}: charged");
            // A cap below the buffer: the read fails while filling it and refunds what it held.
            CAP.with(|c| c.set(64 * 1024));
            PEAK.with(|p| p.set(0));
            let out = run(&tx, t, ix);
            CAP.with(|c| c.set(usize::MAX));
            assert!(
                matches!(out, Err(Error::MemoryBudgetExceeded { .. })),
                "{name} {read}: expected MemoryBudgetExceeded, got {out:?}"
            );
            assert_eq!(HELD.with(Cell::get), 0, "{name} {read}: refunded on error");
            assert!(PEAK.with(Cell::get) <= 64 * 1024, "{name} {read}");
        }
    }
}

#[test]
fn an_index_walk_whose_tie_group_outgrows_the_pool_falls_back() {
    rizzdb_core::query_memory::install_query_memory_hooks(rizzdb_core::QueryMemoryHooks {
        reserve,
        try_reserve,
        release,
    });
    for (name, storage, column) in cases() {
        let (e, t, ix) = engine("items", storage, column);
        let tx = e.begin_read_only();
        let ids: Vec<u64> = tx
            .scan(t)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id.sequence)
            .collect();
        let mut ids = ids;
        ids.sort_unstable();
        let allowed = rizzdb_index::pbitmap::Candidates::from_sorted(ids);
        // The first entry's tie group is its whole category.
        CAP.with(|c| c.set(usize::MAX));
        let walk = tx
            .index_entries_within(ix, false, 1, 1, &allowed, usize::MAX)
            .unwrap();
        assert_eq!(walk.map(|w| w.len()), Some(expected_len("First")), "{name}");
        assert_eq!(HELD.with(Cell::get), 0, "{name}: refunded on return");
        // The pool has room for each chunk the walk reads, not for the tie group it keeps.
        TRY_CAP.with(|c| c.set(16 * 1024));
        let walk = tx
            .index_entries_within(ix, false, 1, 1, &allowed, usize::MAX)
            .unwrap();
        TRY_CAP.with(|c| c.set(usize::MAX));
        assert_eq!(walk, None, "{name}: gives up for the caller's fallback");
        assert_eq!(HELD.with(Cell::get), 0, "{name}: refunded on fallback");
    }
}
