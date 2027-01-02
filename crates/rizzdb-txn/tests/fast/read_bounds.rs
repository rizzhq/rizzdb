//! Whole-range reads poll the running statement's cancellation between chunks and count the
//! buffers they fill against its memory account (`rizzdb_core::ReadBudget`), returning them
//! when they return: primary-key ranges (rows and projected columns), ordered-index ranges (all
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
            name: rizzdb_core::ObjectName::in_public(name),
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
            return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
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
        let _statement = tx.enter_statement(account());
        for (read, run) in READS {
            assert_eq!(
                run(&tx, t, ix).unwrap(),
                expected_len(read),
                "{name} {read}"
            );
            POLLS_LEFT.with(|p| p.set(4));
            let out = run(&tx, t, ix);
            POLLS_LEFT.with(|p| p.set(usize::MAX));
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

/// The statement's resources: the test's account and cancel polls above.
struct Account;

impl rizzdb_core::ctx::Resources for Account {
    fn check_cancel(&self) -> Result<()> {
        cancel_after_polls()
    }
    fn reserve(&self, bytes: usize) -> Result<()> {
        reserve(bytes).map(|_| ())
    }
    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        Ok(try_reserve(bytes).is_some())
    }
    fn release(&self, bytes: usize) {
        release(bytes);
    }
    fn statement_micros(&self) -> i64 {
        0
    }
    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &rizzdb_core::TimeZone::UTC
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn enum_def(
        &self,
        _id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        None
    }
    fn random_u64(&self) -> u64 {
        rizzdb_core::ctx::default_random_u64()
    }
    fn hash_seed(&self) -> (u64, u64) {
        (0, 0)
    }
}

fn account() -> rizzdb_core::ctx::SharedResources {
    rizzdb_core::ctx::SharedResources::new(Arc::new(Account))
}

#[test]
fn whole_range_reads_charge_the_query_pool_and_refund_on_return() {
    for (name, storage, column) in cases() {
        let (e, t, ix) = engine("items", storage, column);
        let tx = e.begin_read_only();
        let _statement = tx.enter_statement(account());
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
    for (name, storage, column) in cases() {
        let (e, t, ix) = engine("items", storage, column);
        let tx = e.begin_read_only();
        let _statement = tx.enter_statement(account());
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

/// A range cursor returns the rows of the whole read (the write set overlaid: an updated,
/// a deleted and an inserted row) a bounded batch at a time, in ascending `RowId` order across
/// batches, for a primary-key range and an ordered-index range; while it is read the pool
/// holds about one batch beside the kept entries, not the range, and it stops at the next
/// batch once the query is cancelled.
#[test]
fn range_cursors_stream_bounded_batches_in_row_id_order() {
    for (name, storage, column) in cases() {
        let (e, t, ix) = engine("items", storage, column);
        let mut tx = e.begin();
        let rows = tx.scan(t).unwrap();
        let id_of = |k: i64| {
            rows.iter()
                .find(|(_, r)| r.values()[0] == Value::Int64(k))
                .map(|(id, _)| *id)
                .unwrap()
        };
        let wide = "u".repeat(300);
        tx.update(
            t,
            id_of(6),
            Row::new(vec![Value::Int64(6), Value::Int64(0), Value::text(&wide)]),
        )
        .unwrap();
        tx.delete(t, id_of(8)).unwrap();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(ROWS + 2),
                Value::Int64(0),
                Value::text("n"),
            ]),
        )
        .unwrap();
        let _statement = tx.enter_statement(account());
        let all = IndexKeep::All;
        type Open = for<'a> fn(&'a Txn<'a>, TableId, IndexId) -> Result<rizzdb_txn::RowCursor<'a>>;
        let opens: [(&str, Open); 2] = [
            ("scan_range_cursor", |tx, t, _| {
                tx.scan_range_cursor(t, &KeyRange::all(), &IndexKeep::All, &COLS)
            }),
            ("index_ranges_cursor", |tx, _, ix| {
                tx.index_ranges_cursor(ix, &[KeyRange::all()], &IndexKeep::All, false, &COLS)
            }),
        ];
        for (read, open) in opens {
            PEAK.with(|p| p.set(0));
            let whole = match read {
                "scan_range_cursor" => tx.scan_range_keep_columns(t, &KeyRange::all(), &all, &COLS),
                _ => tx.index_range_keep_columns(ix, &KeyRange::all(), &all, &COLS),
            }
            .unwrap();
            assert_eq!(whole.len(), usize::try_from(ROWS).unwrap(), "{name} {read}");
            let whole_peak = PEAK.with(Cell::get);
            CAP.with(|c| c.set(usize::MAX));
            PEAK.with(|p| p.set(0));
            let cursor = open(&tx, t, ix).unwrap();
            let (mut ids, mut pads, mut batches) = (Vec::new(), Vec::new(), 0);
            for batch in cursor {
                let batch = batch.unwrap();
                batches += 1;
                assert!(batch.len() <= 8_192, "{name} {read}: a batch is bounded");
                ids.extend_from_slice(&batch.row_ids);
                for r in 0..batch.len() {
                    pads.push(batch.columns[1].get(r));
                }
            }
            assert_eq!(
                HELD.with(Cell::get),
                0,
                "{name} {read}: refunded when dropped"
            );
            assert!(
                batches > 1,
                "{name} {read}: {ROWS} rows of ~150 bytes take batches"
            );
            assert!(
                ids.windows(2).all(|w| w[0] < w[1]),
                "{name} {read}: ascending RowId across batches"
            );
            assert_eq!(ids, whole.row_ids, "{name} {read}: the whole read's rows");
            let at = whole.row_ids.iter().position(|id| *id == id_of(6)).unwrap();
            assert_eq!(pads[at], Value::text(&wide), "{name} {read}: own update");
            assert!(!ids.contains(&id_of(8)), "{name} {read}: own delete");
            // About a batch (256 KiB) beside the kept entries (16 bytes each) plus transient
            // merge-batch slot vectors when own writes fall inside a batch, well below what the
            // whole read holds.
            let peak = PEAK.with(Cell::get);
            assert!(
                peak < whole_peak && peak <= 384 * 1024,
                "{name} {read}: peak {peak}, the whole read's {whole_peak}"
            );
            // Cancelled after the first batch: the next one fails.
            let mut cursor = open(&tx, t, ix).unwrap();
            assert!(cursor.next_batch().unwrap().is_some());
            POLLS_LEFT.with(|p| p.set(0));
            let out = cursor.next_batch();
            POLLS_LEFT.with(|p| p.set(usize::MAX));
            assert!(
                matches!(out, Err(Error::QueryCancelled { .. })),
                "{name} {read}: {out:?}"
            );
        }
    }
}

/// Table streams of wide rows hand over batches of about 4 MiB of values, not of
/// `stream_batch_rows` rows: whole rows and projected columns, over rows in runs and in the
/// memtable, for row and column tables (docs/internals/query-execution.md).
#[test]
fn wide_row_streams_hand_over_byte_bounded_batches() {
    const WIDE: usize = 1 << 20;
    const N: i64 = 12;
    for (name, column) in [("lsm", false), ("column", true)] {
        let cfg = EngineConfig {
            row_storage: RowStorage::Lsm,
            column_primary_tables: if column {
                vec!["wide".to_owned()]
            } else {
                Vec::new()
            },
            test: TestHooks {
                work_batch: 1024,
                ..TestHooks::default()
            },
            maintenance: rizzdb_txn::Maintenance::Manual,
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(SimVfs::new(11)), cfg).unwrap();
        let c = |name: &str, data_type| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable: false,
        };
        let (t, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("wide"),
                columns: vec![c("id", DataType::Int64), c("v", DataType::Text)],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        for half in 0..2 {
            let mut tx = e.begin();
            for id in (half * N / 2 + 1)..=((half + 1) * N / 2) {
                let v = format!("{id}{}", "w".repeat(WIDE));
                tx.insert(t, Row::new(vec![Value::Int64(id), Value::text(&v)]))
                    .unwrap();
            }
            tx.commit().unwrap();
            if half == 0 {
                e.checkpoint().unwrap(); // half the rows in runs, half in the memtable
            }
        }
        let tx = e.begin();
        let cols = [ColumnId::new(0), ColumnId::new(1)];
        let streams: [(&str, rizzdb_txn::BatchStream<'_>); 2] = [
            ("rows_columns", tx.rows_columns(t, &cols).unwrap()),
            ("table_columns", tx.table_columns(t, &cols, &[]).unwrap()),
        ];
        for (read, stream) in streams {
            let (mut rows, mut batches) = (0, 0);
            for batch in stream {
                let batch = batch.unwrap();
                batches += 1;
                rows += batch.len();
                let bytes = rizzdb_core::query_memory::batch_bytes(&batch);
                assert!(
                    bytes <= 6 * WIDE,
                    "{name} {read}: a batch of {} rows holds {bytes} bytes",
                    batch.len()
                );
            }
            assert_eq!(rows, usize::try_from(N).unwrap(), "{name} {read}");
            assert!(batches >= 3, "{name} {read}: {batches} batches");
        }
        // A key range's cursor: its first batch, read before the rows' width is known, takes
        // a few rows, not hundreds of megabyte-wide ones (later batches are sized by bytes).
        let first = tx
            .scan_range_cursor(t, &KeyRange::all(), &IndexKeep::All, &cols)
            .unwrap()
            .next()
            .expect("a first batch")
            .unwrap();
        let bytes = rizzdb_core::query_memory::batch_bytes(&first);
        assert!(
            bytes <= 6 * WIDE,
            "{name} scan_range_cursor: the first batch of {} rows holds {bytes} bytes",
            first.len()
        );
    }
}

/// A projected primary-key range read over a warm row cache gives the rows the cache holds
/// from it and fetches the rest as columns, in key order either way.
#[test]
fn key_range_columns_merge_row_cache_hits_with_fetched_rows() {
    let (e, t, _) = engine("cached", RowStorage::Lsm, false);
    e.checkpoint_flushing().unwrap();
    let ro = e.begin_read_only();
    // Two of every three rows: enough hits that a chunk reads them from the cache.
    for id in (1..=ROWS).filter(|id| id % 3 != 0) {
        ro.get_by_pk(t, &[Value::Int64(id)]).unwrap();
    }
    let cols = [ColumnId::new(2), ColumnId::new(0)];
    let mut got = Vec::new();
    let mut range = KeyRange::all();
    loop {
        let (batch, more) = ro
            .key_range_columns(t, &range, &cols, 100)
            .unwrap()
            .unwrap();
        let n = batch.row_ids.len();
        for i in 0..n {
            got.push(batch.columns[1].get(i));
            assert_eq!(batch.columns[0].get(i), Value::text(&"p".repeat(100)));
        }
        if !more {
            break;
        }
        let key =
            rizzdb_core::Key::encode(&ro.table_def(t).unwrap(), &[got[got.len() - 1].clone()]);
        range = KeyRange {
            lower: std::ops::Bound::Excluded(key.unwrap()),
            upper: std::ops::Bound::Unbounded,
        };
    }
    let want: Vec<Value> = (1..=ROWS).map(Value::Int64).collect();
    assert_eq!(got, want);
}

#[test]
fn seg_orch_resident_meta_read_bounds_verify_cancel_and_fuzz_crcs() {
    use std::sync::atomic::AtomicBool;

    use rizzdb_core::{BitmapColumn, Json, MemoryClass};
    use rizzdb_index::facets::{FacetRequest, FacetSelect};
    use rizzdb_log::Vfs;
    use rizzdb_txn::JsonBitmapPred;

    let vfs = Arc::new(SimVfs::new(0x5e90));
    let vfs_dyn: Arc<dyn Vfs> = Arc::clone(&vfs) as Arc<dyn Vfs>;
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        test: TestHooks {
            work_batch: 32,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(vfs_dyn, cfg).unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "meta".to_owned(),
                    data_type: DataType::Json,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();

    let (bm_ix, _) = e
        .create_bitmap_index(
            "ix_bm",
            t,
            &[BitmapColumn {
                column: ColumnId::new(1),
                bands: None,
            }],
        )
        .unwrap();
    let (jbm_ix, _) = e
        .create_json_bitmap_index("ix_jbm", t, ColumnId::new(2))
        .unwrap();
    let (_fts_ix, _) = e
        .create_fulltext_index("ix_fts", t, vec![ColumnId::new(3)])
        .unwrap();

    let pad = "x".repeat(256);
    let mut tx = e.begin();
    for id in 1..=300_i64 {
        let j = Json::parse(&format!(r#"{{"brand":"acme","pad":"{pad}_{id}"}}"#)).unwrap();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::text("books"),
                Value::Json(j),
                Value::text(&format!("alpha {pad} doc{id}")),
            ]),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    e.checkpoint_flushing().unwrap();

    // 1. BitmapFamily and JsonBitmapFamily must charge ResidentMeta > 0.
    let res_meta = e.memory_manager().used(MemoryClass::ResidentMeta);
    assert!(
        res_meta > 0,
        "expected ResidentMeta > 0 for loaded bitmap + json + fts segments"
    );

    // 2. `Txn::index_lookup` and `Txn::facet_candidates` enforce statement budget and cancel.
    let ro = e.begin_read_only();
    let _st = ro.enter_statement(account());
    CAP.with(|c| c.set(4 * 1024));
    POLLS_LEFT.with(|p| p.set(usize::MAX));
    let err = ro
        .index_lookup(bm_ix, &Value::text("books"))
        .expect_err("tight budget must reject index_lookup");
    assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
    assert_eq!(HELD.with(Cell::get), 0);

    let freq = FacetRequest {
        table: t,
        filters: vec![FacetSelect::new(bm_ix, 0, vec![Value::text("books")])],
        selections: Vec::new(),
        counts: Vec::new(),
        rows: None,
        rows_not: None,
    };
    let err = ro
        .facet_candidates(
            &freq,
            &[ColumnId::new(0), ColumnId::new(1), ColumnId::new(3)],
        )
        .expect_err("tight budget must reject facet_candidates");
    assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
    assert_eq!(HELD.with(Cell::get), 0);
    CAP.with(|c| c.set(usize::MAX));

    // Cancellation mid-lookup.
    POLLS_LEFT.with(|p| p.set(1));
    let err = ro
        .index_lookup(bm_ix, &Value::text("books"))
        .expect_err("cancel must abort index_lookup");
    assert!(matches!(err, Error::QueryCancelled { .. }));
    POLLS_LEFT.with(|p| p.set(usize::MAX));
    drop(_st);
    drop(ro);

    // 3. `own_json_writes` and `own_fts_writes` enforce tight statement budget on uncommitted writes.
    let mut wtx = e.begin();
    for id in 301..=450_i64 {
        let j = Json::parse(&format!(r#"{{"brand":"acme","pad":"{pad}_{id}"}}"#)).unwrap();
        wtx.insert(
            t,
            Row::new(vec![
                Value::Int64(id),
                Value::text("books"),
                Value::Json(j),
                Value::text(&format!("alpha {pad} doc{id}")),
            ]),
        )
        .unwrap();
    }
    let _wst = wtx.enter_statement(account());
    CAP.with(|c| c.set(4 * 1024));
    let err = wtx
        .json_bitmap_eval(
            jbm_ix,
            &[JsonBitmapPred::Values {
                path: "brand",
                values: &[Value::text("acme")],
            }],
        )
        .expect_err("tight budget must reject own_json_writes");
    assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
    assert_eq!(HELD.with(Cell::get), 0);

    let err = wtx
        .fts_search("ix_fts", "alpha", None, 10)
        .expect_err("tight budget must reject own_fts_writes");
    assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
    assert_eq!(HELD.with(Cell::get), 0);
    CAP.with(|c| c.set(usize::MAX));
    drop(_wst);
    drop(wtx);

    // 4. Online `verify_cancellable` cancels cleanly on pre-set cancel flag.
    let cancel = Arc::new(AtomicBool::new(true));
    let err = e
        .verify_cancellable(rizzdb_txn::VerifyOptions::default(), Some(cancel))
        .expect_err("pre-cancelled verify must return QueryCancelled");
    assert!(matches!(err, Error::QueryCancelled { .. }));

    // 5. `fuzz_jbm_bytes` and `fuzz_idx_bytes` exercise inner-block CRC patching on real `.seg` files.
    for name in vfs.list().unwrap() {
        if name.ends_with(".seg") {
            let rf = vfs.open_read(&name).unwrap();
            let len = usize::try_from(rf.len().unwrap()).unwrap();
            let mut bytes = rf.read_at(0, len).unwrap();
            rizzdb_txn::testing::fuzz::fuzz_jbm_bytes(&bytes);
            rizzdb_txn::testing::fuzz::fuzz_idx_bytes(&bytes);
            if bytes.len() > 32 {
                bytes[20] ^= 0xff;
                rizzdb_txn::testing::fuzz::fuzz_jbm_bytes(&bytes);
                rizzdb_txn::testing::fuzz::fuzz_idx_bytes(&bytes);
            }
        }
    }
}

#[test]
fn txn_core_r4_savepoint_seq_overlay_blob_and_bounds() {
    use rizzdb_core::SequenceDef;

    let cfg = EngineConfig {
        test: TestHooks {
            work_batch: 32,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(4929)), cfg).unwrap();
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("items"),
            columns: vec![
                col("id", DataType::Int64),
                col("grp", DataType::Int64),
                col("body", DataType::Text),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (ix, _) = e
        .create_ordered_index("by_grp", t, vec![ColumnId::new(1)], false)
        .unwrap();
    e.wait_index_ready(ix, std::time::Duration::from_secs(10))
        .unwrap();

    // 1. Savepoint rollback clears post-savepoint `staged_seq_overrides` and restores pre-savepoint ones.
    {
        let mut tx = e.begin();
        let sp1 = tx.savepoint();
        tx.create_sequence(
            SequenceDef::new_default(
                rizzdb_core::ObjectName::in_public("s_phantom"),
                DataType::Int64,
                None,
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(
            tx.advance_sequence(&rizzdb_core::ObjectName::in_public("s_phantom"))
                .unwrap(),
            1
        );
        tx.rollback_to(sp1);
        assert!(
            tx.sequence_def(&rizzdb_core::ObjectName::in_public("s_phantom"))
                .is_none(),
            "rolled-back sequence must not persist as a phantom override"
        );
        assert!(matches!(
            tx.advance_sequence(&rizzdb_core::ObjectName::in_public("s_phantom")),
            Err(Error::UnknownTableName { .. })
        ));

        tx.create_sequence(
            SequenceDef::new_default(
                rizzdb_core::ObjectName::in_public("s_alter"),
                DataType::Int64,
                None,
                None,
            )
            .unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(
            tx.advance_sequence(&rizzdb_core::ObjectName::in_public("s_alter"))
                .unwrap(),
            1
        );
        let sp2 = tx.savepoint();
        let mut altered = SequenceDef::new_default(
            rizzdb_core::ObjectName::in_public("s_alter"),
            DataType::Int64,
            None,
            None,
        )
        .unwrap();
        altered.start_value = 100;
        altered.last_value = 100;
        altered.is_called = false;
        tx.alter_sequence_with_restart(altered, true).unwrap();
        assert_eq!(
            tx.advance_sequence(&rizzdb_core::ObjectName::in_public("s_alter"))
                .unwrap(),
            100
        );
        tx.rollback_to(sp2);
        assert_eq!(
            tx.advance_sequence(&rizzdb_core::ObjectName::in_public("s_alter"))
                .unwrap(),
            2,
            "pre-savepoint sequence override must be restored after rolling back ALTER + nextval"
        );
        tx.abort();
    }

    // 2. `index_range_filter_limit` resolves out-of-row blobs on `predicate_columns` for uncommitted rows.
    {
        let mut tx = e.begin();
        let big_match = format!("{}needle{}", "a".repeat(8192), "z".repeat(8192));
        let big_miss = "b".repeat(16384);
        let rid1 = tx
            .insert(
                t,
                Row::new(vec![
                    Value::Int64(1),
                    Value::Int64(10),
                    Value::text(&big_match),
                ]),
            )
            .unwrap();
        let _rid2 = tx
            .insert(
                t,
                Row::new(vec![
                    Value::Int64(2),
                    Value::Int64(10),
                    Value::text(&big_miss),
                ]),
            )
            .unwrap();
        let got = tx
            .index_range_filter_limit(
                ix,
                &KeyRange::all(),
                false,
                10,
                &(0..1),
                None,
                &[ColumnId::new(2)],
                |row| matches!(&row.values()[2], Value::Text(s) if s.contains("needle")),
            )
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, rid1);
        assert_eq!(got[0].1.values()[2], Value::text(&big_match));
        tx.abort();
    }

    // Seed committed rows for overlay read/write bounds & cancel tests.
    {
        let mut tx = e.begin();
        for id in 1..=200_i64 {
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::Int64(id % 5),
                    Value::text("base"),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 3. `update_rows_where` & `delete_rows_where`: no double-apply with prior own writes, plus cancellation.
    {
        let mut tx = e.begin();
        for id in 201..=260_i64 {
            tx.insert(
                t,
                Row::new(vec![Value::Int64(id), Value::Int64(7), Value::text("own")]),
            )
            .unwrap();
        }
        let updated = tx
            .update_rows_where(
                t,
                &[ColumnId::new(1)],
                &[],
                |row| Ok(row.values()[1] == Value::Int64(7) || row.values()[0] == Value::Int64(1)),
                |row, out| {
                    let Value::Int64(g) = row.values()[1] else {
                        unreachable!();
                    };
                    out[0] = Value::Int64(g + 100);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(updated, 61);
        // Verify own-inserted row 201 was updated exactly once (7 -> 107, not 207).
        let r201 = tx.scan_range(t, &KeyRange::all()).unwrap();
        let row201 = r201
            .iter()
            .find(|(_, r)| r.values()[0] == Value::Int64(201))
            .unwrap();
        assert_eq!(row201.1.values()[1], Value::Int64(107));

        let deleted = tx
            .delete_rows_where(t, &[], |row| Ok(row.values()[1] == Value::Int64(107)))
            .unwrap();
        assert_eq!(deleted, 60);

        // Pre-cancelled statement aborts `update_rows_where` and `delete_rows_where`.
        let _st = tx.enter_statement(account());
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            tx.update_rows_where(
                t,
                &[ColumnId::new(1)],
                &[],
                |_| Ok(true),
                |_, out| {
                    out[0] = Value::Int64(0);
                    Ok(())
                }
            ),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            tx.delete_rows_where(t, &[], |_| Ok(true)),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(usize::MAX));
        drop(_st);
        tx.abort();
    }

    // 4. `scan_range_chunks` & `scan_range` (`key_read_unguarded`) meter own writes & poll cancel.
    {
        let mut tx = e.begin();
        let pad = "x".repeat(512);
        for id in 1001..=1400_i64 {
            tx.insert(
                t,
                Row::new(vec![Value::Int64(id), Value::Int64(9), Value::text(&pad)]),
            )
            .unwrap();
        }
        let _st = tx.enter_statement(account());
        HELD.with(|h| h.set(0));
        CAP.with(|c| c.set(4 * 1024));
        let err = tx
            .scan_range_chunks(t, &KeyRange::all(), Some(10), |_| Ok(true))
            .expect_err("tight budget must reject unbounded own_puts in scan_range_chunks");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(HELD.with(Cell::get), 0);

        let err = tx
            .scan_range(t, &KeyRange::all())
            .expect_err("tight budget must reject unbounded own writes in key_read_unguarded");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(HELD.with(Cell::get), 0);

        CAP.with(|c| c.set(usize::MAX));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            tx.scan_range_chunks(t, &KeyRange::all(), Some(10), |_| Ok(true)),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            tx.scan_range(t, &KeyRange::all()),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(usize::MAX));
        drop(_st);
        tx.abort();
    }
}

#[test]
fn seg_orch_and_index_fmt_bounds_and_cancel_regression() {
    use rizzdb_core::{BitmapColumn, Json, JsonPathProj};
    use rizzdb_txn::{FacetRequest, JsonBitmapPred};

    let cfg = EngineConfig {
        test: TestHooks {
            work_batch: 16,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(SimVfs::new(0x99)), cfg).unwrap();
    let c = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                c("id", DataType::Int64),
                c("cat", DataType::Text),
                c("body", DataType::Text),
                c("meta", DataType::Json),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    e.create_ordered_index("ix_cat", t, vec![ColumnId::new(1)], false)
        .unwrap();
    let (ix_bm, _) = e
        .create_bitmap_index(
            "ix_bm",
            t,
            &[BitmapColumn {
                column: ColumnId::new(1),
                bands: None,
            }],
        )
        .unwrap();
    let (ix_jbm, _) = e
        .create_json_bitmap_index("ix_jbm", t, ColumnId::new(3))
        .unwrap();
    e.create_fulltext_index("ix_fts", t, vec![ColumnId::new(2)])
        .unwrap();

    let pad = "p".repeat(120);
    let mut rids = Vec::new();
    {
        let mut tx = e.begin();
        for i in 0..160_i64 {
            let doc = Json::parse(&format!(r#"{{"tag":"t{}","note":"{pad}"}}"#, i % 40)).unwrap();
            let rid = tx
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::text(&format!("cat_{i:04}")),
                        Value::text(&format!("common_term {pad} w{i}")),
                        Value::Json(doc),
                    ]),
                )
                .unwrap();
            rids.push(rid);
        }
        tx.commit().unwrap();
    }
    e.checkpoint_flushing().unwrap();

    // 1. `fetch_rows_columns_with_json` and `lookup_by_scan` honor budget and cancellation.
    {
        let tx = e.begin_read_only();
        let _st = tx.enter_statement(account());
        HELD.with(|h| h.set(0));
        CAP.with(|c| c.set(1024));
        POLLS_LEFT.with(|p| p.set(usize::MAX));

        let err = tx
            .fetch_rows_columns_with_json(
                t,
                &rids,
                &[ColumnId::new(0), ColumnId::new(2)],
                &[JsonPathProj {
                    column: ColumnId::new(3),
                    path: "tag".to_owned(),
                    target_type: DataType::Text,
                }],
            )
            .expect_err("tight budget must reject fetch_rows_columns_with_json");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(HELD.with(Cell::get), 0);

        CAP.with(|c| c.set(64));
        let err = tx
            .lookup_by_scan(ix_bm, &Value::text("cat_0001"))
            .expect_err("tiny budget must reject lookup_by_scan");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(HELD.with(Cell::get), 0);

        CAP.with(|c| c.set(usize::MAX));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            tx.fetch_rows_columns_with_json(t, &rids, &[ColumnId::new(0)], &[]),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(usize::MAX));
        drop(_st);
    }

    // 2. Own writes + bitmap facets, FTS search, and JSON bitmap eval/facets/group counts all
    // enforce ReadBudget and cooperative cancellation.
    {
        let mut tx = e.begin();
        for i in 1000..1120_i64 {
            let doc =
                Json::parse(&format!(r#"{{"tag":"own_{}","note":"{pad}"}}"#, i % 40)).unwrap();
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("own_cat_{i}")),
                    Value::text(&format!("common_term {pad} own{i}")),
                    Value::Json(doc),
                ]),
            )
            .unwrap();
        }
        let _st = tx.enter_statement(account());
        HELD.with(|h| h.set(0));
        CAP.with(|c| c.set(1024));
        POLLS_LEFT.with(|p| p.set(usize::MAX));

        // 2a. Bitmap facet counts (meters own_rows_for_plan + DenseCandidates + counts map).
        let freq = FacetRequest {
            table: t,
            rows: None,
            rows_not: None,
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![rizzdb_txn::IndexColumn::new(ix_bm, 0)],
        };
        assert!(matches!(
            tx.facet_counts_filtered(&freq),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(HELD.with(Cell::get), 0);

        // 2b. FTS search with own writes + committed row fetch.
        assert!(matches!(
            tx.fts_search("ix_fts", "common_term", None, 100),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(HELD.with(Cell::get), 0);

        // 2c. JSON bitmap eval, facet counts, and SQL group counts.
        assert!(matches!(
            tx.json_bitmap_eval(ix_jbm, &[]),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(HELD.with(Cell::get), 0);

        assert!(matches!(
            tx.json_bitmap_facet_counts(ix_jbm, None, None, &[], &[], &["tag".to_owned()]),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(HELD.with(Cell::get), 0);

        assert!(matches!(
            tx.json_bitmap_sql_group_counts(ix_jbm, None, None, &[], &[], "tag", DataType::Text),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(HELD.with(Cell::get), 0);

        // 2d. Cooperative cancellation across all three paths.
        CAP.with(|c| c.set(usize::MAX));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            tx.facet_counts_filtered(&freq),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            tx.fts_search("ix_fts", "common_term", None, 50),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            tx.json_bitmap_eval(
                ix_jbm,
                &[JsonBitmapPred::Values {
                    path: "tag",
                    values: &[Value::text("t0")],
                }]
            ),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(usize::MAX));
        drop(_st);
        tx.abort();
    }
}

#[test]
fn filter_limit_scans_enforce_read_budget_and_cancellation() {
    for (name, storage, column) in cases() {
        let (e, t, ix) = engine("items_fl", storage, column);
        let tx = e.begin_read_only();
        let _statement = tx.enter_statement(account());
        let expected_tie = usize::try_from(ROWS / 2).unwrap();

        type FlRead = (
            &'static str,
            usize,
            fn(&Txn, TableId, IndexId) -> Result<usize>,
        );
        let reads: [FlRead; 4] = [
            (
                "index_range_filter_limit(tie)",
                expected_tie,
                |tx, _, ix| {
                    tx.index_range_filter_limit(
                        ix,
                        &KeyRange::all(),
                        false,
                        1,
                        &(0..1),
                        None,
                        &[],
                        |_| true,
                    )
                    .map(|r| r.len())
                },
            ),
            (
                "index_range_filter_limit_columns_bounded(empty_out,tie)",
                expected_tie,
                |tx, _, ix| {
                    tx.index_range_filter_limit_columns_bounded(
                        ix,
                        &KeyRange::all(),
                        false,
                        1,
                        &(0..1),
                        None,
                        false,
                        None,
                        &[],
                        &[],
                        |_| true,
                    )
                    .map(|b| b.unwrap().len())
                },
            ),
            (
                "index_range_filter_limit_columns_bounded(projected,tie)",
                expected_tie,
                |tx, _, ix| {
                    tx.index_range_filter_limit_columns_bounded(
                        ix,
                        &KeyRange::all(),
                        false,
                        1,
                        &(0..1),
                        None,
                        false,
                        None,
                        &[],
                        &COLS,
                        |_| true,
                    )
                    .map(|b| b.unwrap().len())
                },
            ),
            (
                "scan_range_filter_limit_columns(empty_out)",
                usize::try_from(ROWS).unwrap(),
                |tx, t, _| {
                    tx.scan_range_filter_limit_columns(
                        t,
                        &KeyRange::all(),
                        false,
                        usize::try_from(ROWS).unwrap(),
                        &(0..1),
                        None,
                        false,
                        &[],
                        &[],
                        |_| true,
                    )
                    .map(|b| b.len())
                },
            ),
        ];

        for (label, want, run) in reads {
            CAP.with(|c| c.set(usize::MAX));
            POLLS_LEFT.with(|p| p.set(usize::MAX));
            PEAK.with(|p| p.set(0));
            assert_eq!(run(&tx, t, ix).unwrap(), want, "{name} {label}");
            assert_eq!(HELD.with(Cell::get), 0, "{name} {label}: refunded on ok");
            assert!(PEAK.with(Cell::get) > 16 * 1024, "{name} {label}: metered");

            // Tight budget cap must fail with MemoryBudgetExceeded and refund to zero.
            CAP.with(|c| c.set(8 * 1024));
            PEAK.with(|p| p.set(0));
            let err = run(&tx, t, ix);
            CAP.with(|c| c.set(usize::MAX));
            assert!(
                matches!(err, Err(Error::MemoryBudgetExceeded { .. })),
                "{name} {label}: expected MemoryBudgetExceeded under 8 KiB cap, got {err:?}"
            );
            assert_eq!(HELD.with(Cell::get), 0, "{name} {label}: refunded on oom");
            assert!(
                PEAK.with(Cell::get) <= 8 * 1024,
                "{name} {label}: cap respected"
            );

            // Cooperative cancellation must trip mid-scan.
            POLLS_LEFT.with(|p| p.set(2));
            let cancelled = run(&tx, t, ix);
            POLLS_LEFT.with(|p| p.set(usize::MAX));
            assert!(
                matches!(cancelled, Err(Error::QueryCancelled { .. })),
                "{name} {label}: expected QueryCancelled, got {cancelled:?}"
            );
            assert_eq!(
                HELD.with(Cell::get),
                0,
                "{name} {label}: refunded on cancel"
            );
        }
    }
}

#[test]
fn fts_zero_cache_retained_postings_and_segmented_bitmap_eval_enforce_bounds() {
    use rizzdb_core::{BitmapColumn, RowId};
    use rizzdb_txn::{BitmapScan, FacetRequest, FacetSelect, Maintenance};

    let vfs = Arc::new(SimVfs::new(0x264B));
    let mut cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    // Disable BlockCache (`block_cache = false`) so FTS posting reads bypass `BlockCache` and
    // retained `Arc<PostingList64>`s must be charged directly to `Resources` (`MemoryClass::Query`).
    cfg.lsm.block_cache = false;
    cfg.lsm.memory_budget = 4 << 20;
    let e = Engine::create(vfs, cfg).unwrap();

    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs_bm"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let (ix_bm, _) = e
        .create_bitmap_index(
            "ix_bm",
            t,
            &[BitmapColumn {
                column: ColumnId::new(1),
                bands: None,
            }],
        )
        .unwrap();
    let (_ix_fts, _) = e
        .create_fulltext_index("ix_fts", t, vec![ColumnId::new(2)])
        .unwrap();

    {
        let mut tx = e.begin();
        for i in 0..600_i64 {
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("cat_{}", i % 4)),
                    Value::text(&format!(
                        "alpha beta gamma delta common_tok pref_{:03} row_{i}",
                        i % 32
                    )),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    e.checkpoint_flushing().unwrap();

    // Hold an older snapshot before committing a wave of dirty updates so `facet_matched_rows`
    // and `bitmap_scan` must allocate non-empty `dirty` / `recheck` bitmaps.
    let ro_old = e.begin_read_only();
    {
        let mut tx = e.begin();
        for i in 0..400_i64 {
            tx.update(
                t,
                RowId::new(i as u64),
                Row::new(vec![
                    Value::Int64(i),
                    Value::text("cat_dirty"),
                    Value::text(&format!("updated common_tok row_{i}")),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 1. Zero-cache FTS search (`single_clean_base`) must meter retained `Arc<PostingList64>`s
    // under tight `Resources` budget (exact, prefix, and typo paths).
    {
        let ro = e.begin_read_only();
        let _st = ro.enter_statement(account());
        CAP.with(|c| c.set(usize::MAX));
        POLLS_LEFT.with(|p| p.set(usize::MAX));
        PEAK.with(|p| p.set(0));
        let ok = ro
            .fts_search("ix_fts", "common_tok alpha beta", None, 20)
            .unwrap();
        assert!(ok.total_hits > 0);
        assert_eq!(HELD.with(Cell::get), 0);
        assert!(
            PEAK.with(Cell::get) > 512,
            "zero-cache FTS search must charge retained postings to Resources (peak={})",
            PEAK.with(Cell::get)
        );

        CAP.with(|c| c.set(128));
        assert!(matches!(
            ro.fts_search("ix_fts", "common_tok alpha beta", None, 20),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(HELD.with(Cell::get), 0);
        CAP.with(|c| c.set(usize::MAX));
    }

    // 2. `facet_matched_rows` and `bitmap_scan` on `ro_old` (non-empty `dirty` set) must meter
    // intermediate `Candidates` bitmaps and honor immediate cancellation.
    {
        let _st = ro_old.enter_statement(account());
        let freq = FacetRequest {
            table: t,
            rows: None,
            rows_not: None,
            filters: vec![FacetSelect::new(ix_bm, 0, vec![Value::text("cat_0")])],
            selections: Vec::new(),
            counts: Vec::new(),
        };
        let bscan = BitmapScan {
            table: t,
            conds: vec![FacetSelect::new(ix_bm, 0, vec![Value::text("cat_0")])],
        };

        CAP.with(|c| c.set(usize::MAX));
        POLLS_LEFT.with(|p| p.set(usize::MAX));
        PEAK.with(|p| p.set(0));
        assert!(ro_old.try_facet_matched_rows(&freq).unwrap().is_some());
        assert_eq!(HELD.with(Cell::get), 0);
        assert!(
            PEAK.with(Cell::get) > 0,
            "facet_matched_rows must meter bitmaps"
        );

        CAP.with(|c| c.set(64));
        assert!(matches!(
            ro_old.try_facet_matched_rows(&freq),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(HELD.with(Cell::get), 0);

        assert!(matches!(
            ro_old.bitmap_scan(&bscan, &[ColumnId::ZERO]),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(HELD.with(Cell::get), 0);

        CAP.with(|c| c.set(usize::MAX));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            ro_old.try_facet_matched_rows(&freq),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(0));
        assert!(matches!(
            ro_old.bitmap_scan(&bscan, &[ColumnId::ZERO]),
            Err(Error::QueryCancelled { .. })
        ));
        POLLS_LEFT.with(|p| p.set(usize::MAX));
    }
}

#[test]
fn scan_range_filter_limit_columns_honors_prefilter_rows_exclusion_on_own_writes() {
    use rizzdb_txn::{Candidates, Prefilter};

    let (e, t, _) = engine("pf_own_writes", RowStorage::Lsm, false);
    let mut tx = e.begin();
    let r0 = tx
        .insert(
            t,
            Row::new(vec![
                Value::Int64(ROWS + 1),
                Value::Int64(10),
                Value::text("own0"),
            ]),
        )
        .unwrap();
    let _r1 = tx
        .insert(
            t,
            Row::new(vec![
                Value::Int64(ROWS + 2),
                Value::Int64(20),
                Value::text("own1"),
            ]),
        )
        .unwrap();

    // `Prefilter::Rows` already accounts for own writes: an empty set must return 0 rows, and a
    // set containing only `r0` must exclude the uncommitted own write `r1`.
    let empty = Candidates::new();
    let b_empty = tx
        .scan_range_filter_limit_columns(
            t,
            &KeyRange::all(),
            false,
            10,
            &(0..1),
            Some(Prefilter::Rows(&empty)),
            true,
            &[],
            &[ColumnId::ZERO],
            |_| true,
        )
        .unwrap();
    assert_eq!(b_empty.len(), 0);

    let mut only_r0 = Candidates::new();
    only_r0.insert(r0.sequence);
    let b_one = tx
        .scan_range_filter_limit_columns(
            t,
            &KeyRange::all(),
            false,
            10,
            &(0..1),
            Some(Prefilter::Rows(&only_r0)),
            true,
            &[],
            &[ColumnId::ZERO],
            |_| true,
        )
        .unwrap();
    assert_eq!(b_one.len(), 1);
    assert_eq!(b_one.columns[0].get(0), Value::Int64(ROWS + 1));
    tx.abort();
}

#[test]
fn ordered_index_entries_rows_prefilter_and_facet_candidates_enforce_bounds_and_cancel() {
    use rizzdb_core::BitmapColumn;
    use rizzdb_index::facets::{FacetRequest, FacetSelect};
    use rizzdb_txn::BitmapScan;

    let (e, t, ord_ix) = engine("ord_pf_bounds", RowStorage::Lsm, false);
    let (bm_ix, _) = e
        .create_bitmap_index(
            "ix_bm",
            t,
            &[BitmapColumn {
                column: ColumnId::new(1),
                bands: None,
            }],
        )
        .unwrap();
    e.checkpoint_flushing().unwrap();

    // Open an older snapshot before mutating rows so segmented bitmap evaluation has non-empty
    // `dirty_after` bitmaps.
    let ro_old = e.begin_read_only();
    {
        let mut w = e.begin();
        for k in 1..=200i64 {
            if let Some((rid, _)) = w.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                w.update(
                    t,
                    rid,
                    Row::new(vec![
                        Value::Int64(k),
                        Value::Int64(999),
                        Value::text(&"q".repeat(120)),
                    ]),
                )
                .unwrap();
            }
        }
        w.commit().unwrap();
    }

    let _stmt = ro_old.enter_statement(account());
    let bscan = BitmapScan {
        table: t,
        conds: vec![FacetSelect::new(bm_ix, 0, vec![Value::Int64(0)])],
    };
    let freq = FacetRequest {
        table: t,
        rows: None,
        rows_not: None,
        filters: vec![FacetSelect::new(bm_ix, 0, vec![Value::Int64(0)])],
        selections: Vec::new(),
        counts: Vec::new(),
    };

    // 1. `index_entries` and `index_range` (`index_rows`) must enforce `ReadBudget` and cancel.
    CAP.with(|c| c.set(16 * 1024));
    POLLS_LEFT.with(|p| p.set(usize::MAX));
    assert!(matches!(
        ro_old.index_entries(ord_ix, &KeyRange::all(), None),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(HELD.with(Cell::get), 0);

    assert!(matches!(
        ro_old.index_range(ord_ix, &KeyRange::all(), None),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(HELD.with(Cell::get), 0);

    CAP.with(|c| c.set(usize::MAX));
    POLLS_LEFT.with(|p| p.set(0));
    assert!(matches!(
        ro_old.index_entries(ord_ix, &KeyRange::all(), None),
        Err(Error::QueryCancelled { .. })
    ));
    POLLS_LEFT.with(|p| p.set(0));
    assert!(matches!(
        ro_old.index_range(ord_ix, &KeyRange::all(), None),
        Err(Error::QueryCancelled { .. })
    ));
    POLLS_LEFT.with(|p| p.set(0));
    assert!(matches!(
        ro_old.index_ranges_cursor(ord_ix, &[KeyRange::all()], &IndexKeep::All, false, &COLS),
        Err(Error::QueryCancelled { .. })
    ));

    // 2. `scan_range_filter_limit` and `index_range_filter_limit` with `BitmapScan` prefilter must
    // propagate `MemoryBudgetExceeded` and `QueryCancelled` rather than silently falling back.
    CAP.with(|c| c.set(64));
    POLLS_LEFT.with(|p| p.set(usize::MAX));
    assert!(matches!(
        ro_old.scan_range_filter_limit(
            t,
            &KeyRange::all(),
            false,
            10,
            &(0..1),
            Some(&bscan),
            &[],
            |_| true,
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(HELD.with(Cell::get), 0);

    assert!(matches!(
        ro_old.index_range_filter_limit(
            ord_ix,
            &KeyRange::all(),
            false,
            10,
            &(0..1),
            Some(&bscan),
            &[],
            |_| true,
        ),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(HELD.with(Cell::get), 0);

    CAP.with(|c| c.set(usize::MAX));
    POLLS_LEFT.with(|p| p.set(0));
    assert!(matches!(
        ro_old.scan_range_filter_limit(
            t,
            &KeyRange::all(),
            false,
            10,
            &(0..1),
            Some(&bscan),
            &[],
            |_| true,
        ),
        Err(Error::QueryCancelled { .. })
    ));
    POLLS_LEFT.with(|p| p.set(0));
    assert!(matches!(
        ro_old.index_range_filter_limit(
            ord_ix,
            &KeyRange::all(),
            false,
            10,
            &(0..1),
            Some(&bscan),
            &[],
            |_| true,
        ),
        Err(Error::QueryCancelled { .. })
    ));

    // 3. `try_facet_candidates` (`facet_candidates_segmented`) must meter bitmaps and cancel.
    CAP.with(|c| c.set(64));
    POLLS_LEFT.with(|p| p.set(usize::MAX));
    assert!(matches!(
        ro_old.try_facet_candidates(&freq, &[ColumnId::new(1)]),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(HELD.with(Cell::get), 0);

    CAP.with(|c| c.set(usize::MAX));
    POLLS_LEFT.with(|p| p.set(0));
    assert!(matches!(
        ro_old.try_facet_candidates(&freq, &[ColumnId::new(1)]),
        Err(Error::QueryCancelled { .. })
    ));
    POLLS_LEFT.with(|p| p.set(usize::MAX));
}
