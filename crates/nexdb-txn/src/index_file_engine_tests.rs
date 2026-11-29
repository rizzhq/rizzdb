//! Index file tests that need an engine (Phase 14 item 4; Phase 29c, B18: the engine half,
//! which stays with the engine): round trips from random index histories, replay-exact apply
//! and the end-of-replay settle against a fresh build or the authority, the settle paths'
//! equivalence, the recovery fixtures' files, and the engine-free fixture's agreement with
//! the engine. The decode-rule tests are in `index_file_tests.rs`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, Error, IndexDef, IndexId, Result, Row, RowId, TableDefInput,
    TableId, Timestamp, Value,
};
use nexdb_log::codec::{Writer, Writer as TagWriter, put_data_type, put_value};
use nexdb_log::files::{FileId, FileKind, FileRef, SmallFileWriter};
use nexdb_log::{SimVfs, Vfs};
use proptest::prelude::*;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use roaring::RoaringBitmap;

use crate::index::{IndexWriter, LoadedIndexWriter, SettlePath, WriterImage, exact_root};
use crate::repr::RepId;
use crate::{Engine, EngineConfig, ReadTxn};
use nexdb_index::file::*;

fn engine(vfs: &std::sync::Arc<SimVfs>, work_batch: usize) -> Engine {
    let e = Engine::create(
        vfs.clone(),
        EngineConfig {
            stream_capacity: 8,
            test: crate::TestHooks {
                work_batch,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let column = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            column("id", DataType::Int64),
            column("cat", DataType::Int64),
            column("tag", DataType::Text),
            column("flag", DataType::Bool),
        ],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    for (i, column, _) in INDEXES {
        let (id, _) = e
            .create_index(&format!("i{column}"), T, ColumnId::new(column as u16))
            .unwrap();
        assert_eq!(id, i);
    }
    while e.maintain() != crate::Step::Idle {}
    e
}

fn with_writer<R>(e: &Engine, i: IndexId, f: impl FnOnce(&mut IndexWriter) -> R) -> R {
    let mut guard = e.commit_section().unwrap();
    let writer = guard
        .sync
        .get_mut(RepId::Index(i))
        .unwrap()
        .index_writer()
        .unwrap();
    f(writer)
}

/// A random history driver: puts, inserts and deletes, pinned snapshots (so D keeps rows) and
/// complete prune passes at the version horizon.
struct History {
    rng: ChaCha8Rng,
    keys: i64,
    /// One above the highest sequence allocated (the table's `next_sequence`).
    next_sequence: u64,
    /// Distinct `cat` values.
    cats: i64,
}

impl History {
    fn new(seed: u64) -> Self {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let cats = if rng.random_bool(0.2) {
            300
        } else {
            rng.random_range(1..=6)
        };
        Self {
            rng,
            keys: 0,
            next_sequence: 0,
            cats,
        }
    }

    fn row(&mut self, key: i64) -> Row {
        let tag = match self.rng.random_range(0..20) {
            0 => String::new(),
            1 => "x".repeat(65_536),
            n => format!("tag{}", n % 4),
        };
        Row::new(vec![
            Value::Int64(key),
            Value::Int64(self.rng.random_range(0..self.cats)),
            Value::text(&tag),
            Value::Bool(self.rng.random_bool(0.5)),
        ])
    }

    fn step<'e>(&mut self, e: &'e Engine, pins: &mut Vec<ReadTxn<'e>>) {
        match self.rng.random_range(0..12) {
            0..=7 => {
                let mut tx = e.begin();
                let key = self.rng.random_range(0..self.keys.max(1));
                if self.keys == 0 || self.rng.random_bool(0.3) {
                    let row = self.row(self.keys);
                    let id = tx.insert(T, row).unwrap();
                    self.next_sequence = self.next_sequence.max(id.sequence + 1);
                    self.keys += 1;
                } else if let Some((rid, _)) = tx.get_by_pk(T, &[Value::Int64(key)]).unwrap() {
                    if self.rng.random_bool(0.2) {
                        tx.delete(T, rid).unwrap();
                    } else {
                        let row = self.row(key);
                        tx.update(T, rid, row).unwrap();
                    }
                }
                tx.commit().unwrap();
            }
            8 | 9 => pins.push(e.read_at(e.visible_ts()).unwrap()),
            10 if !pins.is_empty() => {
                pins.swap_remove(self.rng.random_range(0..pins.len()));
            }
            _ => {
                let horizon = e.horizons().version;
                for t in e.tables() {
                    while t.gc.prune(horizon, 2).more {}
                }
                for (i, _, _) in INDEXES {
                    e.prune_index(&e.index_state(i).unwrap(), horizon, &mut || {});
                }
            }
        }
    }
}

fn header(e: &Engine, i: IndexId, data_type: DataType, next_sequence: u64) -> IndexFileHeader {
    let def = e.index_state(i).unwrap().def.clone();
    IndexFileHeader {
        written_at: e.visible_ts(),
        index: i,
        table: def.table,
        next_sequence,
        positions: vec![nexdb_index::file::PositionHeader {
            column: def.bitmap_column().expect("a bitmap index").column,
            data_type,
            bands: def.bitmap_positions()[0].bands.clone(),
        }],
        schema_columns: SLOTS,
    }
}

fn expect(e: &Engine, i: IndexId, data_type: DataType, replay_from: Timestamp) -> IndexFileExpect {
    IndexFileExpect {
        def: e.index_state(i).unwrap().def.clone(),
        data_types: vec![data_type],
        column_slots: SLOTS,
        replay_from,
        max_codes: u32::MAX - 1,
    }
}

/// The image a fresh build at `ts` from the authority holds (bits exact, D empty).
fn fresh_image(e: &Engine, column: usize, ts: Timestamp, upto: u64) -> WriterImage {
    let rows = crate::table::read_all(
        &*e.table(T).unwrap().reader,
        ts,
        nexdb_base::locks::WORK_BOUND,
    )
    .unwrap();
    let root = exact_root(
        ts,
        rows.iter()
            .map(|(id, row)| (id.sequence, &row.values()[column])),
    );
    let mut bitmaps: BTreeMap<Value, Vec<u64>> = BTreeMap::new();
    for (v, b) in root.position(0).bitmaps.iter() {
        bitmaps.insert(v.clone(), b.iter().collect());
    }
    WriterImage {
        bitmaps,
        dirty: Vec::new(),
        dirty_values: BTreeMap::new(),
        latest: rows
            .iter()
            .filter(|(id, _)| id.sequence < upto)
            .map(|(id, row)| (id.sequence, row.values()[column].clone()))
            .collect(),
        unknown: Vec::new(),
        lower: ts,
        rows: rows.len() as u64,
    }
}

/// Writes every index of `e` to `files` (ids 1, 2, 3) from its writer's root; returns the
/// writers' images and the file references.
fn persist_all(
    e: &Engine,
    files: &SimVfs,
    next_sequence: u64,
) -> Vec<(WriterImage, FileRef, IndexFileHeader)> {
    INDEXES
        .iter()
        .map(|&(i, _, data_type)| {
            let header = header(e, i, data_type, next_sequence);
            let (image, root) = with_writer(e, i, |w| {
                w.check_rules(next_sequence);
                (w.image(next_sequence), w.root().clone())
            });
            let id = FileId(u64::from(i.get()) + 1);
            let file = write_index_file(files, id, &header, &root).unwrap();
            (image, file, header)
        })
        .collect()
}

fn load(
    e: &Engine,
    files: &SimVfs,
    i: IndexId,
    data_type: DataType,
    file: &FileRef,
    replay_from: Timestamp,
) -> Result<(LoadedIndexWriter, IndexFileHeader)> {
    LoadedIndexWriter::from_file(
        e.index_state(i).unwrap(),
        e.index_stats.clone(),
        files,
        &names(files),
        file,
        &expect(e, i, data_type, replay_from),
    )
}

/// The loaded writer equals the original by value: bitmaps, D, dirty codes, latest values
/// outside D, `lower`, `rows`; the latest value of every row of D is unresolved (Phase 14 test
/// plan, "Index file: round trip"; codes restricted to values that have bits).
fn assert_round_trip(original: &WriterImage, loaded: &WriterImage) {
    assert_eq!(loaded.bitmaps, original.bitmaps, "bitmaps");
    assert_eq!(loaded.dirty, original.dirty, "D");
    assert_eq!(loaded.dirty_values, original.dirty_values, "dirty codes");
    let clean = |img: &WriterImage| -> BTreeMap<u64, Value> {
        img.latest
            .iter()
            .filter(|(seq, _)| img.dirty.binary_search(seq).is_err())
            .map(|(s, v)| (*s, v.clone()))
            .collect()
    };
    assert_eq!(clean(loaded), clean(original), "latest outside D");
    assert!(
        loaded
            .latest
            .keys()
            .all(|s| original.dirty.binary_search(s).is_err()),
        "no known latest value in D"
    );
    assert_eq!(loaded.unknown, original.dirty, "D unresolved");
    assert_eq!((loaded.lower, loaded.rows), (original.lower, original.rows));
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..nexdb_seed::proptest_config() })]

    /// Exit criterion 1 (index part), round trip: from random index histories (puts, deletes,
    /// prune installs at random horizons under pinned snapshots), every index's writer is
    /// written from its root and loaded back equal.
    #[test]
    fn index_files_round_trip(seed in any::<u64>(), steps in 0_usize..120) {
        let vfs = std::sync::Arc::new(SimVfs::new(1));
        let e = engine(&vfs, 1 + (seed % 3) as usize);
        let mut h = History::new(seed);
        let mut pins = Vec::new();
        for _ in 0..steps {
            h.step(&e, &mut pins);
        }
        let files = SimVfs::new(2);
        let persisted = persist_all(&e, &files, h.next_sequence);
        for (&(i, _, data_type), (image, file, header)) in INDEXES.iter().zip(&persisted) {
            let (loaded, read) = load(&e, &files, i, data_type, file, e.visible_ts()).unwrap();
            prop_assert_eq!(&read, header);
            loaded.check_rules(h.next_sequence);
            assert_round_trip(image, &loaded.image(h.next_sequence));
        }
    }

    /// Exit criterion 3 (index part): replay-exact apply of the WAL after the file's point,
    /// then the settle, equals a fresh build from the authority at `visible_ts` (bits exact,
    /// D empty, `rows` exact), for loaded writers with random D, including unresolved latest
    /// values read from the authority; the point-read and ordered-scan settles agree (settle
    /// paths). `replay_cases_are_not_vacuous` shows the cases reach every branch.
    #[test]
    fn replay_exact_then_settle_equals_a_fresh_build(
        seed in any::<u64>(),
        before in 0_usize..100,
        after in 0_usize..60,
    ) {
        replay_case(seed, before, after);
    }
}

/// What one [`replay_case`] exercised (code review of item 4, L5c).
#[derive(Clone, Copy, Debug, Default)]
struct Coverage {
    /// Loaded rows of D whose latest value replay did not resolve, read from the authority.
    resolved_by_authority: u64,
    /// Loaded rows of D resolved by a replayed put.
    d_put: u64,
    /// Loaded rows of D resolved by a replayed delete.
    d_delete: u64,
    /// Ordered-scan settles that read more than one chunk.
    multi_chunk_scans: u64,
}

impl Coverage {
    fn add(&mut self, other: Coverage) {
        self.resolved_by_authority += other.resolved_by_authority;
        self.d_put += other.d_put;
        self.d_delete += other.d_delete;
        self.multi_chunk_scans += other.multi_chunk_scans;
    }
}

/// One case of `replay_exact_then_settle_equals_a_fresh_build`: `before` history steps, every
/// index written at `C`, `after` more steps, the WAL after `C` replayed into each loaded writer,
/// settled by every path and compared with a fresh build at `visible_ts`.
fn replay_case(seed: u64, before: usize, after: usize) -> Coverage {
    let vfs = std::sync::Arc::new(SimVfs::new(1));
    let work_batch = 1 + (seed % 4) as usize;
    let e = engine(&vfs, work_batch);
    let mut h = History::new(seed);
    let mut pins = Vec::new();
    for _ in 0..before {
        h.step(&e, &mut pins);
    }
    let files = SimVfs::new(2);
    let at = e.visible_ts();
    let persisted = persist_all(&e, &files, h.next_sequence);
    for _ in 0..after {
        h.step(&e, &mut pins);
    }
    let ts = e.visible_ts();
    let records: Vec<_> = nexdb_log::wal::read_wal(&*vfs, at)
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.record)
        .collect();
    assert_eq!(records.len() as u64, ts.get() - at.get());
    let authority = e.table(T).unwrap().reader.clone();
    let mut coverage = Coverage::default();
    for (&(i, column, data_type), (_, file, _)) in INDEXES.iter().zip(&persisted) {
        let expected = fresh_image(&e, column, ts, h.next_sequence);
        let mut images = Vec::new();
        for path in [SettlePath::Auto, SettlePath::Points, SettlePath::Scan] {
            let (mut w, _) = load(&e, &files, i, data_type, file, at).unwrap();
            let file_rows = w.root().rows;
            let mut unresolved: std::collections::BTreeSet<u64> =
                w.image(h.next_sequence).unknown.into_iter().collect();
            let (mut d_put, mut d_delete) = (0, 0);
            for record in &records {
                if let nexdb_log::Record::Commit(c) = record {
                    for m in c.mutations.iter().filter(|m| m.table == T) {
                        if unresolved.remove(&m.row_id.sequence) {
                            match m.op {
                                nexdb_log::MutationOp::Put(_) => d_put += 1,
                                nexdb_log::MutationOp::Patch { .. } => {
                                    unreachable!("test records hold no patches")
                                }
                                nexdb_log::MutationOp::Delete => d_delete += 1,
                            }
                        }
                    }
                }
                w.apply_replay(record).unwrap();
            }
            w.check_rules(h.next_sequence);
            assert_eq!(
                w.image(h.next_sequence).unknown,
                unresolved.iter().copied().collect::<Vec<_>>(),
                "replay resolves exactly the D rows it touches"
            );
            let (w, settled) = w.settle(&*authority, ts, work_batch, path).unwrap();
            assert_eq!(settled.resolved, unresolved.len() as u64);
            let limit = work_batch.max(usize::try_from(file_rows / 64).unwrap()) as u64;
            let want_scan = match path {
                SettlePath::Points => false,
                SettlePath::Scan => settled.resolved > 0,
                SettlePath::Auto => settled.resolved > limit,
            };
            assert_eq!(settled.scanned, want_scan, "path {path:?}");
            assert_eq!(settled.scanned, settled.scan_chunks > 0);
            w.check_rules(h.next_sequence);
            let image = w.image(h.next_sequence);
            assert_eq!(&image, &expected, "index {i} path {path:?}");
            if path == SettlePath::Scan {
                coverage.add(Coverage {
                    resolved_by_authority: settled.resolved,
                    d_put,
                    d_delete,
                    multi_chunk_scans: u64::from(settled.scan_chunks > 1),
                });
            }
            images.push(image);
        }
        assert_eq!(&images[1], &images[2], "settle paths agree");
    }
    coverage
}

/// Phase 24 (ADR 0031 decision 3; spec review round 1, L6): a writer loaded from an index file
/// replays puts that keep a row's value without the dirty-on-change rule (`replay_exact`: no
/// skip counted, the loaded D untouched, every replayed row exact), and after its settle (D
/// empty, every bit exact) the live rule applies: a put keeping the value is skipped and
/// counted, a put changing it enters D.
#[test]
fn a_loaded_writer_replays_unchanged_puts_then_skips_after_settle() {
    use nexdb_index::sync_rep::SyncWriter;
    let vfs = std::sync::Arc::new(SimVfs::new(1));
    let e = engine(&vfs, 4);
    let (i, column, data_type) = INDEXES[0]; // `cat`
    let row = |k: i64, cat: i64| {
        Row::new(vec![
            Value::Int64(k),
            Value::Int64(cat),
            Value::text("t"),
            Value::Bool(false),
        ])
    };
    let mut tx = e.begin();
    let ids: Vec<RowId> = (0..6)
        .map(|k| tx.insert(T, row(k, k % 2)).unwrap())
        .collect();
    tx.commit().unwrap();
    // A complete prune at the visible snapshot: the inserts leave D.
    e.gc();
    let horizon = e.visible_ts();
    for t in e.tables() {
        while t.gc.prune(horizon, 2).more {}
    }
    for (index, _, _) in INDEXES {
        e.prune_index(&e.index_state(index).unwrap(), horizon, &mut || {});
    }
    assert_eq!(e.index_dirty_len(i), Some(0), "clean before the test");
    let put = |k: usize, cat: i64| {
        let mut tx = e.begin();
        tx.update(T, ids[k], row(i64::try_from(k).unwrap(), cat))
            .unwrap();
        tx.commit().unwrap();
    };
    put(0, 7); // row 0 enters D before the file is written
    let next_sequence = 6;
    let files = SimVfs::new(2);
    let at = e.visible_ts();
    let persisted = persist_all(&e, &files, next_sequence);
    assert_eq!(
        persisted[0].0.dirty,
        vec![ids[0].sequence],
        "the file holds D = {{row 0}}"
    );
    put(0, 7); // row 0 (in the file's D) keeps 7
    put(1, 1); // row 1 (outside D) keeps 1: the live writer skips it
    put(2, 5); // row 2 changes
    let ts = e.visible_ts();
    let records: Vec<_> = nexdb_log::wal::read_wal(&*vfs, at)
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.record)
        .collect();
    let skips = || e.index_unchanged_skips(i).unwrap();
    let (mut w, _) = load(&e, &files, i, data_type, &persisted[0].1, at).unwrap();
    let before = skips();
    for record in &records {
        w.apply_replay(record).unwrap();
    }
    assert_eq!(skips(), before, "replay applies no skip");
    w.check_rules(next_sequence);
    let image = w.image(next_sequence);
    assert_eq!(
        image.dirty,
        vec![ids[0].sequence],
        "replay leaves the file's D as it is"
    );
    assert_eq!(image.latest.get(&ids[1].sequence), Some(&Value::Int64(1)));
    assert_eq!(image.latest.get(&ids[2].sequence), Some(&Value::Int64(5)));
    let authority = e.table(T).unwrap().reader.clone();
    let (mut w, _) = w.settle(&*authority, ts, 4, SettlePath::Auto).unwrap();
    w.check_rules(next_sequence);
    assert_eq!(
        w.image(next_sequence),
        fresh_image(&e, column, ts, next_sequence)
    );
    // The live rule after the settle: commits applied to the settled writer directly.
    let Some(nexdb_log::Record::Commit(template)) = records.last().cloned() else {
        panic!("a commit record")
    };
    let commit = |n: u64, k: usize, cat: i64| {
        nexdb_log::Record::Commit(nexdb_log::CommitRecord {
            commit_ts: Timestamp::new(ts.get() + n),
            mutations: vec![nexdb_log::RowMutation {
                table: T,
                row_id: ids[k],
                op: nexdb_log::MutationOp::Put(row(i64::try_from(k).unwrap(), cat)),
            }],
            ..template.clone()
        })
    };
    let before = skips();
    w.apply_private(&commit(1, 1, 1), &[None]); // keeps 1
    assert_eq!(skips(), before + 1, "skipped after the settle");
    assert!(w.image(next_sequence).dirty.is_empty(), "D stays empty");
    w.apply_private(&commit(2, 3, 0), &[None]); // row 3 changes 1 -> 0
    assert_eq!(skips(), before + 1);
    assert_eq!(w.image(next_sequence).dirty, vec![ids[3].sequence]);
    w.check_rules(next_sequence);
}

/// The replay proptest is not vacuous (code review of item 4, L5c): over fixed seeds, its
/// cases resolve loaded D rows from the authority, by replayed puts and by replayed deletes,
/// and run ordered-scan settles of several chunks.
#[test]
fn replay_cases_are_not_vacuous() {
    let mut total = Coverage::default();
    for seed in 0..24 {
        total.add(replay_case(seed, 90, 50));
    }
    eprintln!("replay coverage: {total:?}");
    assert!(total.resolved_by_authority > 0, "{total:?}");
    assert!(total.d_put > 0, "{total:?}");
    assert!(total.d_delete > 0, "{total:?}");
    assert!(total.multi_chunk_scans > 0, "{total:?}");
}

/// Loads `craft` as index 1's file at `replay_from` 6.
fn load_craft(e: &Engine, craft: &Craft) -> Result<(LoadedIndexWriter, IndexFileHeader)> {
    let files = SimVfs::new(3);
    let file = craft.write(&files);
    load(
        e,
        &files,
        IndexId::new(1),
        DataType::Text,
        &file,
        Timestamp::new(6),
    )
}

fn test_engine() -> Engine {
    engine(&std::sync::Arc::new(SimVfs::new(1)), 4)
}

/// Phase 29c (B18): the decode tests' engine-free shared state of each index
/// (`tests::shared`) is the one the engine registers: the same definition and defaults.
#[test]
fn the_decode_fixture_is_the_engines_index_state() {
    let e = test_engine();
    for (i, _, _) in INDEXES {
        let (engine, fixture) = (e.index_state(i).unwrap(), shared(i));
        assert_eq!(engine.def, fixture.def, "{i:?}");
        assert_eq!(engine.defaults, fixture.defaults, "{i:?}");
        assert_eq!(engine.positions, fixture.positions, "{i:?}");
    }
}

/// Inserts rows 0, 1, 2 (`tag` "a", "b", `tag2`) into `e`'s table.
fn three_rows(e: &Engine, tag2: &str) {
    for (key, tag) in [(0, "a"), (1, "b"), (2, tag2)] {
        let mut tx = e.begin();
        tx.insert(
            T,
            Row::new(vec![
                Value::Int64(key),
                Value::Int64(0),
                Value::text(tag),
                Value::Bool(false),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }
}

/// L3 (code review of item 4): a settle whose authority read needs a code past the limit
/// returns an error (both paths) instead of panicking.
#[test]
fn a_settle_past_the_code_limit_is_an_error() {
    let e = test_engine();
    three_rows(&e, "zzz");
    let authority = e.table(T).unwrap().reader.clone();
    for path in [SettlePath::Points, SettlePath::Scan] {
        let (mut w, _) = load_craft(&e, &valid()).unwrap();
        w.set_code_limit(2); // "a" and "b" are interned; row 2 reads "zzz"
        match w.settle(&*authority, e.visible_ts(), 4, path) {
            Err(Error::Unsupported { message }) => {
                assert!(message.starts_with("engine limit"), "{message}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("settled past the code limit"),
        }
    }
    // With room for one more code the same settle succeeds.
    let (mut w, _) = load_craft(&e, &valid()).unwrap();
    w.set_code_limit(3);
    let (w, settled) = w
        .settle(&*authority, e.visible_ts(), 4, SettlePath::Points)
        .unwrap();
    assert_eq!(settled.resolved, 1);
    w.check_rules(3);
}

/// Code review of item 6, L3: a replayed put past the code limit is an error (no panic), so
/// recovery drops the writer with the reason "replay error"; with room for the value the
/// same record applies.
#[test]
fn a_replay_past_the_code_limit_is_an_error() {
    let e = test_engine();
    three_rows(&e, "a");
    let commit = nexdb_log::Record::Commit(nexdb_log::CommitRecord {
        commit_ts: e.visible_ts().next(),
        txn_id: nexdb_core::TxnId::new(100),
        catalog_version: nexdb_core::CatalogVersion::new(1),
        mutations: vec![nexdb_log::RowMutation {
            table: T,
            row_id: RowId::new(0),
            op: nexdb_log::MutationOp::Put(Row::new(vec![
                Value::Int64(0),
                Value::Int64(0),
                Value::text("zzz"),
                Value::Bool(false),
            ])),
        }],
    });
    let (mut w, _) = load_craft(&e, &valid()).unwrap();
    w.set_code_limit(2); // "a" and "b" are interned
    match w.apply_replay(&commit) {
        Err(Error::Unsupported { message }) => {
            assert!(
                message.starts_with("engine limit") && message.ends_with("(replay)"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
    let (mut w, _) = load_craft(&e, &valid()).unwrap();
    w.set_code_limit(3);
    w.apply_replay(&commit).unwrap();
    w.check_rules(3);
}

/// Phase 22 item 9 (the patch rule in replay): a loaded writer replays patches without
/// after-images (a record replayed only for derived components): a patch naming the indexed
/// column moves the row's bit with the value from the record, one not naming it changes
/// nothing.
#[test]
fn a_loaded_index_replays_patches_without_images() {
    let e = test_engine();
    three_rows(&e, "a");
    let craft = Craft {
        values: vec![
            (Value::text("a"), bitmap(&[(0, &[0])])),
            (Value::text("b"), bitmap(&[(0, &[1, 2])])),
        ],
        dirty: bitmap(&[]),
        ..valid()
    };
    let (mut w, _) = load_craft(&e, &craft).unwrap();
    let patch = |ts: u64, column: u16, value: Value| {
        nexdb_log::Record::Commit(nexdb_log::CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: nexdb_core::TxnId::new(100 + ts),
            catalog_version: nexdb_core::CatalogVersion::new(1),
            mutations: vec![nexdb_log::RowMutation {
                table: T,
                row_id: RowId::new(0),
                op: nexdb_log::MutationOp::Patch {
                    base_ts: Timestamp::new(ts - 1),
                    slots: vec![(ColumnId::new(column), value)],
                },
            }],
        })
    };
    let before = w.image(3);
    w.apply_replay(&patch(7, 1, Value::Int64(5))).unwrap();
    assert_eq!(
        w.image(3),
        before,
        "a patch of another column changes nothing"
    );
    w.apply_replay(&patch(8, 2, Value::text("b"))).unwrap();
    let image = w.image(3);
    assert!(!image.bitmaps.contains_key(&Value::text("a")), "{image:?}");
    assert_eq!(image.bitmaps[&Value::text("b")], vec![0, 1, 2]);
}

/// L1 (code review of item 4): only the settle turns a loaded writer into an
/// [`IndexWriter`] (a `LoadedIndexWriter` has no commit apply, prune install, publish or
/// attach); the settled writer then applies commits like an attached one.
#[test]
fn a_settled_writer_applies_commits_like_a_built_one() {
    use nexdb_index::sync_rep::SyncWriter;
    let e = test_engine();
    three_rows(&e, "a");
    let authority = e.table(T).unwrap().reader.clone();
    let (w, _) = load_craft(&e, &valid()).unwrap();
    let (mut w, _): (IndexWriter, _) = w
        .settle(&*authority, e.visible_ts(), 4, SettlePath::Points)
        .unwrap();
    w.check_rules(3);
    assert!(w.image(3).dirty.is_empty());
    let commit = nexdb_log::Record::Commit(nexdb_log::CommitRecord {
        commit_ts: e.visible_ts().next(),
        txn_id: nexdb_core::TxnId::new(100),
        catalog_version: nexdb_core::CatalogVersion::new(1),
        mutations: vec![nexdb_log::RowMutation {
            table: T,
            row_id: RowId::new(0),
            op: nexdb_log::MutationOp::Put(Row::new(vec![
                Value::Int64(0),
                Value::Int64(0),
                Value::text("b"),
                Value::Bool(false),
            ])),
        }],
    });
    w.apply_private(&commit, &[None]);
    w.check_rules(3);
    let image = w.image(3);
    assert_eq!(image.dirty, vec![0]);
    let both: std::collections::BTreeSet<Value> =
        [Value::text("a"), Value::text("b")].into_iter().collect();
    assert_eq!(image.dirty_values[&0], both);
}

/// NULL index values (code review of item 4, L5a). Indexed columns are NOT NULL (ADR 0008,
/// `TableDef` validation), so no engine history holds one; the format allows NULL (X5), so a
/// root with a NULL bitmap (here on a row of D and a clean row) round trips, and replayed NULL
/// puts resolve rows of D and move clean rows, as for any other value.
#[test]
fn null_values_round_trip_and_replay() {
    let e = test_engine();
    let mut c = valid();
    c.values.insert(0, (Value::Null, bitmap(&[(0, &[2])])));
    let (w, header) = load_craft(&e, &c).unwrap();
    w.check_rules(3);
    // Round trip through the writer: written from the loaded root, loaded back equal.
    let files = SimVfs::new(4);
    let file = write_index_file(&files, FileId(11), &header, w.root()).unwrap();
    let (mut w2, _) = load(
        &e,
        &files,
        IndexId::new(1),
        DataType::Text,
        &file,
        Timestamp::new(6),
    )
    .unwrap();
    assert_eq!(w2.image(3), w.image(3));
    assert_eq!(w2.image(3).dirty_values[&2].len(), 3);
    // Replay: row 0 ("a", clean) and row 2 (D) are put NULL, row 1 is deleted.
    let put = |seq: u64| nexdb_log::RowMutation {
        table: T,
        row_id: RowId::new(seq),
        op: nexdb_log::MutationOp::Put(Row::new(vec![
            Value::Int64(seq as i64),
            Value::Int64(0),
            Value::Null,
            Value::Bool(false),
        ])),
    };
    let commit = nexdb_log::Record::Commit(nexdb_log::CommitRecord {
        commit_ts: Timestamp::new(7),
        txn_id: nexdb_core::TxnId::new(7),
        catalog_version: nexdb_core::CatalogVersion::new(1),
        mutations: vec![
            put(0),
            put(2),
            nexdb_log::RowMutation {
                table: T,
                row_id: RowId::new(1),
                op: nexdb_log::MutationOp::Delete,
            },
        ],
    });
    w2.apply_replay(&commit).unwrap();
    w2.check_rules(3);
    assert!(w2.image(3).unknown.is_empty(), "replay resolved row 2");
    let authority = e.table(T).unwrap().reader.clone();
    let (w2, settled) = w2
        .settle(&*authority, Timestamp::new(7), 4, SettlePath::Auto)
        .unwrap();
    assert_eq!((settled.rows, settled.resolved), (1, 0));
    w2.check_rules(3);
    let image = w2.image(3);
    let bitmaps: BTreeMap<Value, Vec<u64>> = [(Value::Null, vec![0, 2])].into_iter().collect();
    assert_eq!(image.bitmaps, bitmaps);
    assert_eq!(
        image.latest,
        [(0, Value::Null), (2, Value::Null)].into_iter().collect()
    );
    assert_eq!((image.lower, image.rows), (Timestamp::new(7), 2));
}

/// The `FixtureBuilder` hook with the real encoder: an index entry's file loads as the exact
/// index at its `written_at` (the recovery matrix fixtures of item 6 use it).
#[test]
fn fixture_index_files_load_as_the_model() {
    use nexdb_log::manifest::{DerivedState, RepKey};
    use nexdb_log::testing::FixtureBuilder;
    use nexdb_log::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};

    let table = nexdb_core::TableDef {
        id: T,
        name: "t".to_owned(),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "cat".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
        storage: nexdb_core::TableStorage::Reference,
        evolution: Default::default(),
    };
    let index = IndexDef {
        id: IndexId::ZERO,
        name: "i".to_owned(),
        table: T,
        kind: nexdb_core::IndexKind::Bitmap {
            columns: vec![nexdb_core::BitmapColumn::plain(ColumnId::new(1))],
        },
    };
    let catalog = |ts: u64, version: u64, change| {
        Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(ts),
            catalog_version: nexdb_core::CatalogVersion::new(version),
            change,
        })
    };
    let put = |ts: u64, seq: u64, key: i64, cat: i64| {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: nexdb_core::TxnId::new(ts),
            catalog_version: nexdb_core::CatalogVersion::new(if ts < 4 { 1 } else { 2 }),
            mutations: vec![RowMutation {
                table: T,
                row_id: RowId::new(seq),
                op: MutationOp::Put(Row::new(vec![Value::Int64(key), Value::Int64(cat)])),
            }],
        })
    };
    let records = vec![
        catalog(1, 1, CatalogChange::CreateTable(table)),
        put(2, 0, 10, 1),
        put(3, 1, 11, 2),
        catalog(4, 2, CatalogChange::CreateIndex(index.clone())),
        put(5, 0, 10, 2),
        put(6, 2, 12, 1),
    ];
    let vfs = SimVfs::new(4);
    let manifest = FixtureBuilder::new(records)
        .system_at(6)
        .derived_at(RepKey::Index(IndexId::ZERO), 5)
        .derived_files(std::sync::Arc::new(crate::testing::write_derived_file))
        .write(&vfs)
        .unwrap();
    let DerivedState::Persisted(entry) = manifest.derived[&RepKey::Index(IndexId::ZERO)] else {
        panic!("a persisted entry");
    };
    let e = engine(&std::sync::Arc::new(SimVfs::new(1)), 4);
    let shared = e.index_state(IndexId::ZERO).unwrap();
    assert_eq!(shared.def.bitmap_column(), index.bitmap_column());
    let (w, header) = LoadedIndexWriter::from_file(
        shared,
        e.index_stats.clone(),
        &vfs,
        &names(&vfs),
        &entry.file,
        &IndexFileExpect {
            def: index,
            data_types: vec![DataType::Int64],
            column_slots: 2,
            replay_from: entry.replay_from,
            max_codes: u32::MAX - 1,
        },
    )
    .unwrap();
    assert_eq!(
        (
            header.written_at,
            header.next_sequence,
            header.schema_columns
        ),
        (Timestamp::new(5), 2, 2)
    );
    w.check_rules(3);
    let image = w.image(3);
    let expected: BTreeMap<Value, Vec<u64>> = [(Value::Int64(2), vec![0, 1])].into_iter().collect();
    assert_eq!(image.bitmaps, expected);
    assert!(image.dirty.is_empty());
    assert_eq!((image.lower, image.rows), (Timestamp::new(5), 2));
}

/// Phase 24b (exit 1, M5: `from_loaded`, the patch slot of `replay_exact`, `settle_loaded`): a
/// banded index (`cat` at `[3, 7]`, through `create_bitmap_index`) with rows of D written to
/// a file loads back equal, with codes that are band numbers; its replay of band-crossing and
/// in-band patches (no images: the slot's value is banded), puts and deletes, then the settle,
/// equals a fresh build by band at `visible_ts`, by every settle path.
#[test]
fn a_banded_index_file_round_trips_replays_and_settles() {
    let vfs = std::sync::Arc::new(SimVfs::new(9));
    let e = engine(&vfs, 2);
    let bands =
        nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(3), Value::Int64(7)]).unwrap();
    let (b, _) = e
        .create_bitmap_index(
            "banded",
            T,
            &[nexdb_core::BitmapColumn {
                column: ColumnId::new(1),
                bands: Some(bands.clone()),
            }],
        )
        .unwrap();
    let band = |cat: i64| Value::Int64([3, 7].iter().filter(|x| **x <= cat).count() as i64);
    let row = |k: i64, cat: i64| {
        Row::new(vec![
            Value::Int64(k),
            Value::Int64(cat),
            Value::text("t"),
            Value::Bool(false),
        ])
    };
    let mut tx = e.begin();
    for k in 0..12 {
        tx.insert(T, row(k, k)).unwrap();
    }
    tx.commit().unwrap();
    while e.maintain() != crate::Step::Idle {}
    let patch = |e: &Engine, k: i64, cat: i64| {
        let mut tx = e.begin();
        let (rid, _) = tx.get_by_pk(T, &[Value::Int64(k)]).unwrap().unwrap();
        tx.update_columns(T, rid, &[(ColumnId::new(1), Value::Int64(cat))])
            .unwrap();
        tx.commit().unwrap();
    };
    // Rows of D under a pin: a crossing (1 → 9) and a delete; an in-band patch (4 → 6) skips.
    let pin = e.begin_read_only();
    patch(&e, 1, 9);
    patch(&e, 4, 6);
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(10)]).unwrap().unwrap();
    tx.delete(T, rid).unwrap();
    tx.commit().unwrap();
    let next_sequence = 12;
    let files = SimVfs::new(2);
    let at = e.visible_ts();
    let header = header(&e, b, DataType::Int64, next_sequence);
    assert_eq!(header.positions[0].bands, Some(bands));
    let (original, root) = with_writer(&e, b, |w| {
        w.check_rules(next_sequence);
        (w.image(next_sequence), w.root().clone())
    });
    assert_eq!(original.dirty.len(), 2, "the crossing and the delete");
    let file = write_index_file(&files, FileId(4), &header, &root).unwrap();
    let (loaded, read) = load(&e, &files, b, DataType::Int64, &file, at).unwrap();
    assert_eq!(read.positions, header.positions);
    assert_round_trip(&original, &loaded.image(next_sequence));
    for v in loaded.image(next_sequence).bitmaps.keys() {
        assert!(matches!(v, Value::Int64(0..=2)), "a band number: {v:?}");
    }
    // After the file: a crossing patch (2 → 8), an in-band patch (5 → 6), a crossing of a
    // dirty row back (1 → 0), a put, a delete and an insert.
    patch(&e, 2, 8);
    patch(&e, 5, 6);
    patch(&e, 1, 0);
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(3)]).unwrap().unwrap();
    tx.update(T, rid, row(3, 11)).unwrap();
    let (rid, _) = tx.get_by_pk(T, &[Value::Int64(6)]).unwrap().unwrap();
    tx.delete(T, rid).unwrap();
    tx.commit().unwrap();
    drop(pin);
    let ts = e.visible_ts();
    let records: Vec<_> = nexdb_log::wal::read_wal(&*vfs, at)
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.record)
        .collect();
    let authority = e.table(T).unwrap().reader.clone();
    // The fresh build by band (the test's own bound search).
    let rows = crate::table::read_all(&*authority, ts, nexdb_base::locks::WORK_BOUND).unwrap();
    let mut bitmaps: BTreeMap<Value, Vec<u64>> = BTreeMap::new();
    let mut latest = BTreeMap::new();
    for (id, r) in &rows {
        let Value::Int64(cat) = r.values()[1] else {
            unreachable!()
        };
        bitmaps.entry(band(cat)).or_default().push(id.sequence);
        latest.insert(id.sequence, band(cat));
    }
    let expected = WriterImage {
        bitmaps,
        dirty: Vec::new(),
        dirty_values: BTreeMap::new(),
        latest,
        unknown: Vec::new(),
        lower: ts,
        rows: rows.len() as u64,
    };
    for path in [SettlePath::Auto, SettlePath::Points, SettlePath::Scan] {
        let (mut w, _) = load(&e, &files, b, DataType::Int64, &file, at).unwrap();
        for record in &records {
            w.apply_replay(record).unwrap();
        }
        w.check_rules(next_sequence);
        // The replayed crossing moved row 2 to band 2 at once (outside D: exact).
        assert_eq!(
            w.image(next_sequence).latest.get(&2),
            Some(&Value::Int64(2)),
            "{path:?}"
        );
        let (w, _) = w.settle(&*authority, ts, 2, path).unwrap();
        w.check_rules(next_sequence);
        assert_eq!(w.image(next_sequence), expected, "{path:?}");
    }
    // The live writer agrees with the fresh build by its rows' latest bands.
    with_writer(&e, b, |w| {
        w.check_rules(next_sequence);
        assert_eq!(w.image(next_sequence).latest, expected.latest);
    });
}

/// Phase 24b item 6 (exit 4): a seven-position index (two banded) with rows of D at several
/// positions written to a file and loaded back equals the writer at every position (codes of
/// the banded positions are band numbers); the loaded writer's replay of the later commits
/// (patches of single positions, puts, deletes, inserts) and its settle, by every path, equal
/// a fresh build at every position.
#[test]
fn a_seven_position_index_file_round_trips_replays_and_settles() {
    let vfs = std::sync::Arc::new(SimVfs::new(17));
    let e = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let names_ = [
        "id", "brand", "category", "color", "size", "material", "price", "stock",
    ];
    let (t, _) = e
        .create_table(TableDefInput {
            name: "p".to_owned(),
            columns: names_.iter().map(|n| col(n)).collect(),
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    let bands = |b: &[i64]| {
        nexdb_core::Bands::new(
            DataType::Int64,
            b.iter().map(|v| Value::Int64(*v)).collect(),
        )
        .unwrap()
    };
    let mut positions: Vec<nexdb_core::BitmapColumn> = (1..=5)
        .map(|c| nexdb_core::BitmapColumn::plain(ColumnId::new(c)))
        .collect();
    positions.push(nexdb_core::BitmapColumn {
        column: ColumnId::new(6),
        bands: Some(bands(&[100, 200])),
    });
    positions.push(nexdb_core::BitmapColumn {
        column: ColumnId::new(7),
        bands: Some(bands(&[1])),
    });
    let row = |k: i64, price: i64, stock: i64| {
        Row::new(
            [k, k % 3, k % 5, k % 7, k % 2, k % 4, price, stock]
                .map(Value::Int64)
                .to_vec(),
        )
    };
    let mut tx = e.begin();
    for k in 0..30 {
        tx.insert(t, row(k, 20 * k, k % 4)).unwrap();
    }
    tx.commit().unwrap();
    let (i, _) = e.create_bitmap_index("facets", t, &positions).unwrap();
    while e.maintain() != crate::Step::Idle {}
    let patch = |e: &Engine, k: i64, column: u16, v: i64| {
        let mut tx = e.begin();
        let (rid, _) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap().unwrap();
        tx.update_columns(t, rid, &[(ColumnId::new(column), Value::Int64(v))])
            .unwrap();
        tx.commit().unwrap();
    };
    let pin = e.begin_read_only();
    patch(&e, 1, 6, 450); // price crosses
    patch(&e, 2, 7, 0); // stock crosses
    patch(&e, 3, 3, 6); // color changes
    patch(&e, 4, 6, 85); // price in band
    let upto = 40;
    let def = e.index_state(i).unwrap().def.clone();
    let table = e.begin().table_def(t).unwrap().clone();
    let header = IndexFileHeader {
        written_at: e.visible_ts(),
        index: i,
        table: t,
        next_sequence: 30,
        positions: IndexFileHeader::positions_of(&def, &table),
        schema_columns: 8,
    };
    let (originals, root) = with_writer(&e, i, |w| {
        w.check_rules(upto);
        (
            (0..7).map(|p| w.image_at(p, upto)).collect::<Vec<_>>(),
            w.root().clone(),
        )
    });
    assert!(originals[5].dirty.contains(&1) && originals[6].dirty.contains(&2));
    assert!(originals[2].dirty.contains(&3) && originals[0].dirty.is_empty());
    let files = SimVfs::new(4);
    let at = e.visible_ts();
    let file = write_index_file(&files, FileId(9), &header, &root).unwrap();
    let expect = IndexFileExpect {
        def: def.clone(),
        data_types: vec![DataType::Int64; 7],
        column_slots: 8,
        replay_from: at,
        max_codes: u32::MAX - 1,
    };
    let load = || {
        LoadedIndexWriter::from_file(
            e.index_state(i).unwrap(),
            e.index_stats.clone(),
            &files,
            &names(&files),
            &file,
            &expect,
        )
        .unwrap()
        .0
    };
    let loaded = load();
    for (p, original) in originals.iter().enumerate() {
        assert_round_trip(original, &loaded.writer_image_at(p, upto));
    }
    drop(pin);
    patch(&e, 1, 6, 10); // price back
    patch(&e, 5, 7, 0); // stock crosses
    patch(&e, 6, 1, 9); // brand
    let mut tx = e.begin();
    let (rid, _) = tx.get_by_pk(t, &[Value::Int64(7)]).unwrap().unwrap();
    tx.delete(t, rid).unwrap();
    tx.insert(t, row(31, 300, 5)).unwrap();
    tx.commit().unwrap();
    let records: Vec<_> = nexdb_log::wal::read_wal(&*vfs, at)
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.record)
        .collect();
    let authority = e.table(t).unwrap().reader.clone();
    let ts = e.visible_ts();
    let fresh = {
        use crate::handover::SyncBuild;
        let mut w = crate::index::IndexBuild::for_tests(&e, i)
            .build(&e, ts)
            .unwrap();
        let w: &mut IndexWriter = w.index_writer().unwrap();
        (0..7).map(|p| w.image_at(p, upto)).collect::<Vec<_>>()
    };
    for path in [SettlePath::Auto, SettlePath::Points, SettlePath::Scan] {
        let mut w = load();
        for record in &records {
            w.apply_replay(record).unwrap();
        }
        let (w, _) = w.settle(&*authority, ts, 4, path).unwrap();
        w.check_rules(upto);
        for (p, fresh) in fresh.iter().enumerate() {
            assert_eq!(&w.image_at(p, upto), fresh, "{path:?} position {p}");
        }
    }
}

// ---- The engine-free fixture of the decode tests (Phase 29c item 7: a copy of
// `index_file_tests.rs`'s, so that the decode tests move to `nexdb-index` whole at I3; the
// next commit after the move makes both files use one fixture in the index crate's
// `testing` module) ----

/// The one-byte codec tag of a P0 data type (the index file's column type).
fn p0_type_tag(t: DataType) -> u8 {
    let mut w = TagWriter::new();
    put_data_type(&mut w, t);
    w.into_bytes()[0]
}

const T: TableId = TableId::ZERO;

/// The indexes: on `cat` (Int64), `tag` (Text), `flag` (Bool). Indexed columns are NOT NULL
/// (ADR 0008), so NULL index values are covered by `null_values_round_trip_and_replay`.
const INDEXES: [(IndexId, usize, DataType); 3] = [
    (IndexId::new(0), 1, DataType::Int64),
    (IndexId::new(1), 2, DataType::Text),
    (IndexId::new(2), 3, DataType::Bool),
];

/// The table's column slots.
const SLOTS: u32 = 4;

fn names(vfs: &SimVfs) -> Vec<String> {
    let mut names = vfs.list().unwrap();
    names.sort();
    names
}

/// The table of the engine-free fixture: `id`, `cat` (Int64), `tag` (Text), `flag` (Bool),
/// as the engine tests' table (Phase 29c, B18).
fn index_def(i: IndexId) -> IndexDef {
    let (_, column, _) = INDEXES[usize::try_from(i.get()).unwrap()];
    IndexDef {
        id: i,
        name: format!("i{column}"),
        table: T,
        kind: nexdb_core::IndexKind::Bitmap {
            columns: vec![nexdb_core::BitmapColumn::plain(ColumnId::new(
                column as u16,
            ))],
        },
    }
}

/// Index `i`'s shared state as the engine registers it (Phase 29c, B18: no engine; the engine
/// tests pin that the two agree).
fn shared(i: IndexId) -> nexdb_base::sync::Arc<crate::index::IndexShared> {
    nexdb_base::sync::Arc::new(crate::index::IndexShared::new(
        index_def(i),
        vec![Value::Null],
    ))
}

/// The body of a crafted file.
#[derive(Clone)]
struct Craft {
    written_at: u64,
    index: u32,
    table: u32,
    next_sequence: u64,
    column: u32,
    type_tag: u8,
    schema_columns: u32,
    lower: u64,
    rows: u64,
    /// Phase 24b: `position_count` and the position's bounds (`band_count` is their number).
    position_count: u8,
    /// Bytes after `type_tag` (a decimal's precision and scale).
    type_extra: Vec<u8>,
    bounds: Vec<Value>,
    /// `None`: `values.len()`.
    value_count: Option<u32>,
    values: Vec<(Value, Vec<u8>)>,
    dirty: Vec<u8>,
    trailing: Vec<u8>,
    /// `None`: `value_count`.
    footer_count: Option<u64>,
}

/// A bitmap in the file's layout from `(key, values)` chunks.
fn bitmap(chunks: &[(u64, &[u32])]) -> Vec<u8> {
    let raw: Vec<(u64, Vec<u8>)> = chunks
        .iter()
        .map(|(key, values)| {
            let mut bytes = Vec::new();
            values
                .iter()
                .copied()
                .collect::<RoaringBitmap>()
                .serialize_into(&mut bytes)
                .unwrap();
            (*key, bytes)
        })
        .collect();
    raw_bitmap(&raw)
}

fn raw_bitmap(chunks: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut out = (chunks.len() as u32).to_le_bytes().to_vec();
    for (key, bytes) in chunks {
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
    }
    out
}

/// Index 1 (`tag`, Text) at `written_at` 5: rows 0 = "a", 1 = "b", 2 in D with bits for "a"
/// and "b", `rows` 3, `next_sequence` 3.
fn valid() -> Craft {
    Craft {
        written_at: 5,
        index: 1,
        table: 0,
        next_sequence: 3,
        column: 2,
        type_tag: p0_type_tag(DataType::Text),
        schema_columns: SLOTS,
        lower: 4,
        rows: 3,
        position_count: 1,
        type_extra: Vec::new(),
        bounds: Vec::new(),
        value_count: None,
        values: vec![
            (Value::text("a"), bitmap(&[(0, &[0, 2])])),
            (Value::text("b"), bitmap(&[(0, &[1, 2])])),
        ],
        dirty: bitmap(&[(0, &[2])]),
        trailing: Vec::new(),
        footer_count: None,
    }
}

impl Craft {
    fn body(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.written_at);
        w.u32(self.index);
        w.u32(self.table);
        w.u64(self.next_sequence);
        w.u32(self.schema_columns);
        w.u64(self.lower);
        w.u64(self.rows);
        w.u8(self.position_count);
        w.u32(self.column);
        w.u8(self.type_tag);
        for b in &self.type_extra {
            w.u8(*b);
        }
        w.u8(u8::try_from(self.bounds.len()).unwrap());
        for b in &self.bounds {
            put_value(&mut w, b);
        }
        w.u32(self.count());
        let mut out = w.into_bytes();
        for (v, b) in &self.values {
            let mut w = Writer::new();
            put_value(&mut w, v);
            out.extend_from_slice(&w.into_bytes());
            out.extend_from_slice(b);
        }
        out.extend_from_slice(&self.dirty);
        out.extend_from_slice(&self.trailing);
        out
    }

    fn count(&self) -> u32 {
        self.value_count.unwrap_or(self.values.len() as u32)
    }

    /// Writes the file as id 7 with valid envelope and CRCs.
    fn write(&self, vfs: &SimVfs) -> FileRef {
        let mut f = SmallFileWriter::create(vfs, FileKind::Index, FileId(7)).unwrap();
        f.append(&self.body()).unwrap();
        f.finish(self.footer_count.unwrap_or(u64::from(self.count())))
            .unwrap()
    }
}
