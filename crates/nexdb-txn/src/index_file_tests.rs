//! Index file tests (Phase 14 item 4): round trips from random index histories, the decode
//! rules X1–X10 crafted with valid CRCs, truncations and bit flips, replay-exact apply and the
//! end-of-replay settle against a fresh build, and the settle paths' equivalence.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use nexdb_core::{ColumnDef, Row, RowId, TableDefInput};
use nexdb_log::SimVfs;
use nexdb_log::codec::{Writer as TagWriter, put_data_type};
use nexdb_log::files::{HEADER_LEN, file_name};
use proptest::prelude::*;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use super::*;

/// The one-byte codec tag of a P0 data type (the index file's column type).
fn p0_type_tag(t: DataType) -> u8 {
    let mut w = TagWriter::new();
    put_data_type(&mut w, t);
    w.into_bytes()[0]
}
use crate::index::{IndexWriter, SettlePath, WriterImage, exact_root};
use crate::repr::RepId;
use crate::{Engine, EngineConfig, ReadTxn};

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
        .as_any_mut()
        .downcast_mut::<IndexWriter>()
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
        positions: vec![crate::index_file::PositionHeader {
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

fn names(vfs: &SimVfs) -> Vec<String> {
    let mut names = vfs.list().unwrap();
    names.sort();
    names
}

/// The image a fresh build at `ts` from the authority holds (bits exact, D empty).
fn fresh_image(e: &Engine, column: usize, ts: Timestamp, upto: u64) -> WriterImage {
    let rows =
        crate::table::read_all(&*e.table(T).unwrap().reader, ts, crate::locks::WORK_BOUND).unwrap();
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
    use crate::synchronous::SyncWriter;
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

/// A large index (10 000 values of 150-byte text, 20 000 rows, a D with extra bits): the body
/// spans several read slices and values; round trip by value.
#[test]
fn a_large_index_file_round_trips_across_read_slices() {
    let vfs = std::sync::Arc::new(SimVfs::new(1));
    let e = engine(&vfs, 64);
    let (i, column, data_type) = INDEXES[1];
    let _ = column;
    let value = |n: u64| Value::text(&format!("{n:0>150}"));
    let values: Vec<Value> = (0..10_000).map(value).collect();
    let mut root = exact_root(
        Timestamp::new(5),
        (0..20_000_u64).map(|seq| (seq, &values[(seq % 10_000) as usize])),
    );
    let mut original_dirty = BTreeMap::new();
    for seq in (0..20_000_u64).step_by(7) {
        crate::index::position_mut(&mut root.positions, 0)
            .dirty
            .insert(seq);
        let extra = &values[((seq + 1) % 10_000) as usize];
        let mut b = root.position(0).bitmaps.get(extra).unwrap().clone();
        b.insert(seq);
        crate::index::position_mut(&mut root.positions, 0)
            .bitmaps
            .insert(extra.clone(), b);
        original_dirty.insert(
            seq,
            [values[(seq % 10_000) as usize].clone(), extra.clone()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
        );
    }
    let files = SimVfs::new(2);
    let header = IndexFileHeader {
        written_at: Timestamp::new(6),
        ..header(&e, i, data_type, 20_000)
    };
    let file = write_index_file(&files, FileId(9), &header, &root).unwrap();
    assert!(file.len > READ_SLICE as u64, "{} bytes", file.len);
    let (w, _) = load(&e, &files, i, data_type, &file, Timestamp::new(6)).unwrap();
    let image = w.image(20_000);
    assert_eq!(image.bitmaps.len(), 10_000);
    for (v, seqs) in &image.bitmaps {
        assert_eq!(
            seqs,
            &root
                .position(0)
                .bitmaps
                .get(v)
                .unwrap()
                .iter()
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(image.dirty_values, original_dirty);
    assert_eq!(
        image.unknown,
        root.position(0).dirty.iter().collect::<Vec<_>>()
    );
    assert_eq!(image.latest.len(), 20_000 - original_dirty.len());
    assert_eq!((image.lower, image.rows), (Timestamp::new(5), 20_000));
    // `heap_bytes` counts at least the latest-value pages (5 × 16 KiB) and the interned and
    // keyed strings (2 × 10 000 × 150 B), and stays within a small factor of the file.
    let heap = w.heap_bytes();
    assert!(heap >= 5 * 16_384 + 2 * 10_000 * 150, "{heap}");
    assert!(
        heap <= 10 * file.len as usize,
        "{heap} against {} file bytes",
        file.len
    );
}

// ---- Crafted files (valid CRCs): every rule X1–X11 (body version 2, one position) ----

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

#[track_caller]
fn rejects<T>(result: Result<T>, reason: &str) {
    match result {
        Err(Error::CheckpointCorrupted { reason: r, .. }) => {
            assert!(r.starts_with(reason), "expected {reason:?}, got {r:?}");
        }
        Err(e) => panic!("expected {reason:?}, got {e:?}"),
        Ok(_) => panic!("expected {reason:?}, the file loaded"),
    }
}

fn test_engine() -> Engine {
    engine(&std::sync::Arc::new(SimVfs::new(1)), 4)
}

#[test]
fn the_crafted_base_file_loads() {
    let e = test_engine();
    let (w, header) = load_craft(&e, &valid()).unwrap();
    assert_eq!(header.written_at, Timestamp::new(5));
    w.check_rules(3);
    let image = w.image(3);
    assert_eq!(image.unknown, vec![2]);
    assert_eq!(image.latest.len(), 2);
}

#[test]
fn x1_envelope_and_file_reference() {
    let e = test_engine();
    let files = SimVfs::new(3);
    let file = valid().write(&files);
    let expect = expect(&e, IndexId::new(1), DataType::Text, Timestamp::new(6));
    let open = |file: &FileRef, names: &[String]| {
        LoadedIndexWriter::from_file(
            e.index_state(IndexId::new(1)).unwrap(),
            e.index_stats.clone(),
            &files,
            names,
            file,
            &expect,
        )
    };
    rejects(open(&file, &[]), "X1: file missing");
    let listing = names(&files);
    rejects(
        open(
            &FileRef {
                len: file.len + 1,
                ..file
            },
            &listing,
        ),
        "X1: length",
    );
    rejects(
        open(
            &FileRef {
                footer_crc: file.footer_crc ^ 1,
                ..file
            },
            &listing,
        ),
        "X1: footer CRC does not match the manifest",
    );
    // The same bytes under another id: the header names id 7.
    let bytes = files.open(&file_name(FileId(7), FileKind::Index)).unwrap();
    let bytes = bytes.read_at(0, file.len as usize).unwrap();
    let mut other = files
        .create(&file_name(FileId(8), FileKind::Index))
        .unwrap();
    other.append(&bytes).unwrap();
    other.sync().unwrap();
    rejects(
        open(
            &FileRef {
                id: FileId(8),
                ..file
            },
            &names(&files),
        ),
        "X1: header id 7",
    );
}

#[test]
fn x1_the_body_crc() {
    let e = test_engine();
    let files = SimVfs::new(3);
    let craft = valid();
    let file = craft.write(&files);
    let name = file_name(FileId(7), FileKind::Index);
    let mut bytes = files
        .open(&name)
        .unwrap()
        .read_at(0, file.len as usize)
        .unwrap();
    // `rows` is the last fixed field before position_count: flip its high byte.
    bytes[HEADER_LEN + FIXED_LEN - 1 - 1] ^= 0x40;
    files.remove(&name).unwrap();
    let mut f = files.create(&name).unwrap();
    f.append(&bytes).unwrap();
    f.sync().unwrap();
    rejects(
        load(
            &e,
            &files,
            IndexId::new(1),
            DataType::Text,
            &file,
            Timestamp::new(6),
        ),
        "X1: body CRC",
    );
}

#[test]
fn x2_body_consumed_exactly_and_the_footer_count() {
    let e = test_engine();
    rejects(
        load_craft(
            &e,
            &Craft {
                trailing: vec![0],
                ..valid()
            },
        ),
        "X2: 1 trailing body bytes",
    );
    rejects(
        load_craft(
            &e,
            &Craft {
                footer_count: Some(3),
                ..valid()
            },
        ),
        "X2: value_count sum 2, footer count 3",
    );
    let mut cut = valid();
    cut.values.truncate(1);
    cut.value_count = Some(2);
    cut.dirty.clear();
    rejects(load_craft(&e, &cut), "X2: body ends inside value 1");
    let mut short = valid();
    short.values.clear();
    short.dirty.clear();
    short.value_count = Some(0);
    let mut bytes = short.body();
    bytes.truncate(FIXED_LEN - 1);
    let files = SimVfs::new(3);
    let mut f = SmallFileWriter::create(&files, FileKind::Index, FileId(7)).unwrap();
    f.append(&bytes).unwrap();
    let file = f.finish(0).unwrap();
    rejects(
        load(
            &e,
            &files,
            IndexId::new(1),
            DataType::Text,
            &file,
            Timestamp::new(6),
        ),
        "X2: body shorter than its fixed fields",
    );
}

#[test]
fn x3_identity() {
    let e = test_engine();
    for (craft, reason) in [
        (
            Craft {
                index: 0,
                ..valid()
            },
            "X3: index 0 of table 0",
        ),
        (
            Craft {
                table: 1,
                ..valid()
            },
            "X3: index 1 of table 1",
        ),
        (
            Craft {
                column: 1,
                ..valid()
            },
            "X11: position 0: column or type",
        ),
        (
            Craft {
                column: 1 << 16 | 2,
                ..valid()
            },
            "X11: position 0: column or type",
        ),
        (
            Craft {
                type_tag: p0_type_tag(DataType::Int64),
                ..valid()
            },
            "X11: position 0: column or type",
        ),
        (
            Craft {
                type_tag: 9,
                ..valid()
            },
            "X11: position 0: column or type",
        ),
        (
            Craft {
                schema_columns: 5,
                ..valid()
            },
            "X3: schema_columns 5 above the table's 4 column slots",
        ),
    ] {
        rejects(load_craft(&e, &craft), reason);
    }
}

#[test]
fn x4_points() {
    let e = test_engine();
    rejects(
        load_craft(
            &e,
            &Craft {
                written_at: 7,
                lower: 7,
                ..valid()
            },
        ),
        "X4: written_at 7 above replay_from 6",
    );
    rejects(
        load_craft(
            &e,
            &Craft {
                lower: 6,
                ..valid()
            },
        ),
        "X4: lower 6 above written_at 5",
    );
    // written_at < replay_from (a raised entry) and lower = written_at are valid.
    load_craft(
        &e,
        &Craft {
            lower: 5,
            ..valid()
        },
    )
    .unwrap();
}

#[test]
fn x5_values_ascending_and_typed() {
    let e = test_engine();
    let mut c = valid();
    c.values.swap(0, 1);
    rejects(
        load_craft(&e, &c),
        "X5: position 0: value 1 not strictly ascending",
    );
    let mut c = valid();
    c.values[1].0 = Value::text("a");
    rejects(
        load_craft(&e, &c),
        "X5: position 0: value 1 not strictly ascending",
    );
    let mut c = valid();
    c.values[0].0 = Value::Int64(1);
    rejects(
        load_craft(&e, &c),
        "X5: position 0: value 0 Int64(1) is not of type Text",
    );
    // NULL is allowed (ADR 0008) and sorts first.
    let mut c = valid();
    c.values.insert(0, (Value::Null, bitmap(&[(0, &[2])])));
    load_craft(&e, &c).unwrap();
    // An undecodable value.
    let mut c = valid();
    c.values.clear();
    c.value_count = Some(1);
    c.dirty = vec![9];
    rejects(load_craft(&e, &c), "X5: value 0: invalid value tag 9");
}

#[test]
fn x6_the_code_limit_is_checked_before_interning() {
    let e = test_engine();
    let files = SimVfs::new(3);
    let file = valid().write(&files);
    let result = LoadedIndexWriter::from_file(
        e.index_state(IndexId::new(1)).unwrap(),
        e.index_stats.clone(),
        &files,
        &names(&files),
        &file,
        &IndexFileExpect {
            max_codes: 1,
            ..expect(&e, IndexId::new(1), DataType::Text, Timestamp::new(6))
        },
    );
    rejects(result, "X6: position 0: 2 values above the code limit 1");
}

/// Phase 24b (exit 4): rule X11, the positions against the definition (one position read).
#[test]
fn x11_positions_columns_types_and_bands() {
    let e = test_engine();
    for (craft, reason) in [
        (
            Craft {
                position_count: 0,
                ..valid()
            },
            "X11: 0 positions, index 1 has 1",
        ),
        (
            Craft {
                position_count: 2,
                ..valid()
            },
            "X11: 2 positions, index 1 has 1",
        ),
        (
            Craft {
                bounds: vec![Value::text("m")],
                ..valid()
            },
            "X11: position 0: bands",
        ),
    ] {
        rejects(load_craft(&e, &craft), reason);
    }
}

/// A banded definition of index 1 on column 2 at `[1, 10]` (bands 0, 1, 2), and a crafted
/// valid file of it: rows 0 and 1 in band 0 and 2, row 2 in D with bits for both.
fn banded() -> (IndexFileExpect, Craft) {
    let bands =
        nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1), Value::Int64(10)]).unwrap();
    let def = IndexDef {
        id: IndexId::new(1),
        name: "banded".to_owned(),
        table: TableId::ZERO,
        kind: nexdb_core::IndexKind::Bitmap {
            columns: vec![nexdb_core::BitmapColumn {
                column: ColumnId::new(2),
                bands: Some(bands),
            }],
        },
    };
    let expect = IndexFileExpect {
        def,
        data_types: vec![DataType::Int64],
        column_slots: SLOTS,
        replay_from: Timestamp::new(6),
        max_codes: u32::MAX - 1,
    };
    let craft = Craft {
        type_tag: p0_type_tag(DataType::Int64),
        bounds: vec![Value::Int64(1), Value::Int64(10)],
        values: vec![
            (Value::Int64(0), bitmap(&[(0, &[0, 2])])),
            (Value::Int64(2), bitmap(&[(0, &[1, 2])])),
        ],
        ..valid()
    };
    (expect, craft)
}

/// Reads `craft` with `expect` (rules X1–X8 and X11; no writer).
fn read_craft(craft: &Craft, expect: &IndexFileExpect) -> Result<LoadedIndex> {
    let files = SimVfs::new(3);
    let file = craft.write(&files);
    read_index_file(&files, &names(&files), &file, expect)
}

/// Phase 24b (exit 4, review round 1 M3): a banded position's file reads with its bands; X5
/// wants `Int64` band numbers in `0..=band_count`, X6 at most `band_count + 1` values, X11 the
/// definition's bounds.
#[test]
fn banded_positions_x5_x6_and_x11() {
    let (expect, craft) = banded();
    let loaded = read_craft(&craft, &expect).unwrap();
    assert_eq!(
        loaded.header.positions[0].bands,
        expect.def.bitmap_positions()[0].bands
    );
    assert_eq!(loaded.positions[0].values.len(), 2);
    let mut c = craft.clone();
    c.values[1].0 = Value::Int64(3);
    rejects(
        read_craft(&c, &expect),
        "X5: position 0: value 1 Int64(3) is not a band of 0..=2",
    );
    let mut c = craft.clone();
    c.values[0].0 = Value::Int64(-1);
    rejects(read_craft(&c, &expect), "X5: position 0: value 0 Int64(-1)");
    let mut c = craft.clone();
    c.values[1].0 = Value::text("x");
    rejects(read_craft(&c, &expect), "X5: position 0: value 1 Text");
    let mut c = craft.clone();
    c.values = (0..4)
        .map(|v| (Value::Int64(v), bitmap(&[(0, &[0])])))
        .collect();
    rejects(
        read_craft(&c, &expect),
        "X6: position 0: 4 values above the code limit 3",
    );
    let mut c = craft.clone();
    c.bounds[1] = Value::Int64(11);
    rejects(read_craft(&c, &expect), "X11: position 0: bands");
    let mut c = craft.clone();
    c.bounds.pop();
    rejects(read_craft(&c, &expect), "X11: position 0: bands");
    // Phase 29a (criterion 6): bounds that are not strictly ascending values of one variant
    // fail at decode, before the comparison with the definition. A `band_count` is a `u8` and
    // 0 means unbanded, so an empty or a 256-entry list cannot be written.
    for bad in [
        vec![Value::Int64(10), Value::Int64(1)],
        vec![Value::Int64(1), Value::Int64(1)],
        vec![Value::Int64(1), Value::Int64(10), Value::Int64(10)],
        vec![Value::Int64(1), Value::text("a")],
        vec![Value::Null, Value::Int64(1)],
    ] {
        let c = Craft {
            bounds: bad,
            ..craft.clone()
        };
        rejects(read_craft(&c, &expect), "X11: position 0: band bounds: ");
    }
    // An unbanded file under the banded definition, and the other way round.
    let c = Craft {
        bounds: Vec::new(),
        ..craft.clone()
    };
    rejects(read_craft(&c, &expect), "X11: position 0: bands");
    // Every bound type a banded position can have reads back (decimal, date, timestamp tags).
    let money = DataType::decimal(14, 2).unwrap();
    for (ty, bound) in [
        (money, Value::decimal(1_000, 2).unwrap()),
        (DataType::Date, Value::date_days(3).unwrap()),
        (DataType::Timestamp, Value::timestamp_micros(-1).unwrap()),
    ] {
        let mut expect = expect.clone();
        expect.data_types = vec![ty];
        let nexdb_core::IndexKind::Bitmap { columns } = &mut expect.def.kind else {
            unreachable!()
        };
        columns[0].bands = Some(nexdb_core::Bands::new(ty, vec![bound.clone()]).unwrap());
        let mut type_tag = Writer::new();
        put_data_type(&mut type_tag, ty);
        let type_bytes = type_tag.into_bytes();
        let mut c = Craft {
            bounds: vec![bound],
            values: vec![(Value::Int64(1), bitmap(&[(0, &[0, 1, 2])]))],
            ..craft.clone()
        };
        c.type_tag = type_bytes[0];
        c.type_extra = type_bytes[1..].to_vec();
        let loaded = read_craft(&c, &expect).unwrap();
        assert_eq!(
            loaded.header.positions[0].bands,
            expect.def.bitmap_positions()[0].bands,
            "{ty:?}"
        );
        assert_eq!(loaded.header.positions[0].data_type, ty);
    }
    // A bound with an unknown value tag.
    let mut c = craft.clone();
    c.bounds.clear();
    let mut bytes = c.body();
    // After the fixed fields, the column and the Int64 type tag: band_count 1, then tag 9.
    let at = FIXED_LEN + 4 + 1;
    bytes.truncate(at);
    bytes.extend_from_slice(&[1, 9]);
    let files = SimVfs::new(3);
    let mut f = SmallFileWriter::create(&files, FileKind::Index, FileId(7)).unwrap();
    f.append(&bytes).unwrap();
    let file = f.finish(0).unwrap();
    rejects(
        read_index_file(&files, &names(&files), &file, &expect),
        "X11: position 0: band bound 0",
    );
}

#[test]
fn x7_bitmap_structure() {
    let e = test_engine();
    let roaring = |values: &[u32]| {
        let mut bytes = Vec::new();
        values
            .iter()
            .copied()
            .collect::<RoaringBitmap>()
            .serialize_into(&mut bytes)
            .unwrap();
        bytes
    };
    let mut c = valid();
    c.values[0].1 = raw_bitmap(&[]);
    rejects(
        load_craft(&e, &c),
        "X7: position 0: bitmap of value 0: no chunk",
    );
    let mut c = valid();
    c.next_sequence = 1 << 20;
    c.values[0].1 = bitmap(&[(1, &[0]), (1, &[2])]);
    rejects(
        load_craft(&e, &c),
        "X7: position 0: bitmap of value 0: chunk keys not",
    );
    let mut c = valid();
    c.values[0].1 = bitmap(&[(0, &[0, 2]), (1, &[])]);
    rejects(
        load_craft(&e, &c),
        "X7: position 0: bitmap of value 0: chunk 1 empty",
    );
    let mut c = valid();
    c.values[1].1 = raw_bitmap(&[(0, roaring(&[1, 2, 1 << 16]))]);
    rejects(
        load_craft(&e, &c),
        "X7: position 0: bitmap of value 1: chunk 0 holds 65536",
    );
    let mut c = valid();
    let mut bytes = roaring(&[1, 2]);
    bytes.push(0);
    c.values[1].1 = raw_bitmap(&[(0, bytes)]);
    rejects(
        load_craft(&e, &c),
        "X7: position 0: bitmap of value 1: chunk 0: Roaring bytes not consumed",
    );
    let mut c = valid();
    c.dirty = raw_bitmap(&[(0, vec![1, 2, 3, 4, 5])]);
    rejects(load_craft(&e, &c), "X7: position 0: D: chunk 0:");
}

/// Portable Roaring bytes without run containers (cookie 12346) from `(key, values)`
/// containers in the given order, keys not checked (crafted chunks, M1).
fn roaring_no_runs(containers: &[(u16, &[u16])]) -> Vec<u8> {
    let mut out = 12_346_u32.to_le_bytes().to_vec();
    out.extend_from_slice(&(containers.len() as u32).to_le_bytes());
    for (key, values) in containers {
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&((values.len() - 1) as u16).to_le_bytes());
    }
    let mut offset = 8 + containers.len() * 8;
    for (_, values) in containers {
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += values.len() * 2;
    }
    for (_, values) in containers {
        for v in *values {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

/// Portable Roaring bytes with run containers (cookie 12347; fewer than 4 containers, so no
/// offsets): each container one run `[start, start + len]`.
fn roaring_runs(containers: &[(u16, u16, u16)]) -> Vec<u8> {
    let n = containers.len();
    assert!((1..4).contains(&n));
    let mut out = (12_347_u32 | ((n as u32 - 1) << 16)).to_le_bytes().to_vec();
    out.push((1_u8 << n) - 1); // every container is a run container
    for (key, _, len) in containers {
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    for (_, start, len) in containers {
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    out
}

/// M1 (code review of item 4): Roaring bytes that `deserialize_from` accepts with container
/// keys out of order, duplicated or above 0 are rejected as X7, in value bitmaps and in D,
/// in both container formats; one run container of key 0 still loads.
#[test]
fn x7_a_chunk_is_one_roaring_container_of_key_zero() {
    let e = test_engine();
    let crafted = [
        ("[1, 0]", roaring_no_runs(&[(1, &[0]), (0, &[0, 2])])),
        ("[0, 0]", roaring_no_runs(&[(0, &[0]), (0, &[2])])),
        (
            "[0xFFFF, 0]",
            roaring_no_runs(&[(0xFFFF, &[1]), (0, &[0, 2])]),
        ),
        ("runs [1]", roaring_runs(&[(1, 0, 0)])),
        (
            "runs [1, 0]",
            roaring_runs(&[(1, 0, 0), (0, 0, 0), (0, 2, 0)]),
        ),
    ];
    for (name, bytes) in crafted {
        // The hazard: roaring accepts the bytes, and every crafted chunk but `runs [1]` passes
        // the `max() < 2^16` check and the X8 bound (`max()` reads the last container only).
        let mut slice = &bytes[..];
        let chunk = RoaringBitmap::deserialize_from(&mut slice).unwrap();
        assert!(slice.is_empty(), "{name}");
        if name != "runs [1]" {
            assert!(chunk.max().unwrap() < 3, "{name}");
        }
        // `runs [1]` is caught by its maximum (65 536), the others by the container check.
        let reason = if name == "runs [1]" {
            " holds 65536"
        } else {
            ": not one Roaring container of key 0"
        };
        let mut c = valid();
        c.values[0].1 = raw_bitmap(&[(0, bytes.clone())]);
        rejects(
            load_craft(&e, &c),
            &format!("X7: position 0: bitmap of value 0: chunk 0{reason}"),
        );
        let mut c = valid();
        c.dirty = raw_bitmap(&[(0, bytes)]);
        rejects(
            load_craft(&e, &c),
            &format!("X7: position 0: D: chunk 0{reason}"),
        );
    }
    // One run container of key 0 holding row 2: a valid D.
    let mut c = valid();
    c.dirty = raw_bitmap(&[(0, roaring_runs(&[(0, 2, 0)]))]);
    let (w, _) = load_craft(&e, &c).unwrap();
    assert_eq!(w.image(3).unknown, vec![2]);
}

/// L2 (code review of item 4): a crafted file naming a row at `2^40` (below its own
/// `next_sequence`, so X8 passes) costs one latest-value page, not pages up to it.
#[test]
fn a_row_far_above_the_others_costs_one_page() {
    let e = test_engine();
    let far = 1_u64 << 40;
    let mut c = valid();
    c.next_sequence = far + 1;
    c.dirty = bitmap(&[(0, &[2]), (far >> 16, &[0])]);
    let (w, _) = load_craft(&e, &c).unwrap();
    let heap = w.heap_bytes();
    assert!(heap < 64 * 1024, "{heap} heap bytes");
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

/// Code review of item 6, L7: a value whose bitmap emptied and is set again goes into the
/// value map as the interned value (one `Arc<str>`, the one `heap_bytes` counts), not the
/// record's copy: `check_rules` asserts every key shares its string with its code's value.
#[test]
fn a_re_added_value_is_the_interned_one() {
    let e = test_engine();
    let craft = Craft {
        values: vec![
            (Value::text("a"), bitmap(&[(0, &[0])])),
            (Value::text("b"), bitmap(&[(0, &[1, 2])])),
        ],
        dirty: bitmap(&[]),
        ..valid()
    };
    let (mut w, _) = load_craft(&e, &craft).unwrap();
    let put = |ts: u64, tag: &str| {
        nexdb_log::Record::Commit(nexdb_log::CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: nexdb_core::TxnId::new(100 + ts),
            catalog_version: nexdb_core::CatalogVersion::new(1),
            mutations: vec![nexdb_log::RowMutation {
                table: T,
                row_id: RowId::new(0),
                op: nexdb_log::MutationOp::Put(Row::new(vec![
                    Value::Int64(0),
                    Value::Int64(0),
                    Value::text(tag), // a fresh `Arc<str>`
                    Value::Bool(false),
                ])),
            }],
        })
    };
    w.apply_replay(&put(7, "b")).unwrap(); // "a" loses its last bit and leaves the map
    assert!(!w.image(3).bitmaps.contains_key(&Value::text("a")));
    w.apply_replay(&put(8, "a")).unwrap();
    w.check_rules(3);
    assert_eq!(w.image(3).bitmaps[&Value::text("a")], vec![0]);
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
    use crate::synchronous::SyncWriter;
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

#[test]
fn x8_rows_below_next_sequence() {
    let e = test_engine();
    rejects(
        load_craft(
            &e,
            &Craft {
                next_sequence: 2,
                ..valid()
            },
        ),
        "X8: position 0: bitmap of value 0: chunk 0 holds a row at or above next_sequence 2",
    );
    let mut c = valid();
    c.dirty = bitmap(&[(0, &[2]), (1, &[0])]);
    rejects(load_craft(&e, &c), "X8: position 0: D: chunk 1");
    let mut c = valid();
    c.dirty = bitmap(&[(u64::MAX >> 15, &[0])]);
    rejects(load_craft(&e, &c), "X8: position 0: D:");
}

#[test]
fn x9_a_clean_row_has_at_most_one_bit() {
    let e = test_engine();
    let mut c = valid();
    c.dirty = bitmap(&[]);
    c.rows = 2;
    rejects(
        load_craft(&e, &c),
        "X9: position 0: clean row 2 has bits for",
    );
}

#[test]
fn x10_the_row_count() {
    let e = test_engine();
    // Clean rows with a bit: 0 and 1; |D| = 1.
    rejects(
        load_craft(&e, &Craft { rows: 1, ..valid() }),
        "X10: position 0: rows 1 outside [2, 2 + |D| 1]",
    );
    rejects(
        load_craft(&e, &Craft { rows: 4, ..valid() }),
        "X10: position 0: rows 4 outside",
    );
    load_craft(&e, &Craft { rows: 2, ..valid() }).unwrap();
}

/// Every truncation and every single-bit flip of a valid file is rejected (exit criterion 1).
#[test]
fn every_truncation_and_bit_flip_is_rejected() {
    let e = test_engine();
    let files = SimVfs::new(3);
    let file = valid().write(&files);
    let name = file_name(FileId(7), FileKind::Index);
    let bytes = files
        .open(&name)
        .unwrap()
        .read_at(0, file.len as usize)
        .unwrap();
    let replace = |bytes: &[u8]| {
        files.remove(&name).unwrap();
        let mut f = files.create(&name).unwrap();
        f.append(bytes).unwrap();
        f.sync().unwrap();
        load(
            &e,
            &files,
            IndexId::new(1),
            DataType::Text,
            &file,
            Timestamp::new(6),
        )
    };
    for len in 0..bytes.len() {
        let result = replace(&bytes[..len]);
        assert!(
            matches!(result, Err(Error::CheckpointCorrupted { .. })),
            "truncation to {len}"
        );
    }
    for bit in 0..bytes.len() * 8 {
        let mut flipped = bytes.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        let result = replace(&flipped);
        assert!(
            matches!(result, Err(Error::CheckpointCorrupted { .. })),
            "bit {bit}"
        );
    }
    replace(&bytes).unwrap();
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
    let rows = crate::table::read_all(&*authority, ts, crate::locks::WORK_BOUND).unwrap();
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

/// Phase 24b item 6: the second position of [`two_positions`]: `cat` (slot 1, `Int64`) banded
/// at `[1]`, rows 0 in band 0 and 1 in band 1, row 2 in D with bits for both, in the file's
/// layout (column, type, bounds, values, D).
fn second_position(values: &[(i64, &[u32])], dirty: &[u32], column: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(column);
    w.u8(p0_type_tag(DataType::Int64));
    w.u8(1);
    put_value(&mut w, &Value::Int64(1));
    w.u32(u32::try_from(values.len()).unwrap());
    let mut out = w.into_bytes();
    for (v, rows) in values {
        let mut w = Writer::new();
        put_value(&mut w, &Value::Int64(*v));
        out.extend_from_slice(&w.into_bytes());
        out.extend_from_slice(&bitmap(&[(0, rows)]));
    }
    if dirty.is_empty() {
        out.extend_from_slice(&bitmap(&[]));
    } else {
        out.extend_from_slice(&bitmap(&[(0, dirty)]));
    }
    out
}

/// A two-position definition of index 1 (`tag` unbanded, `cat` banded at `[1]`) and its valid
/// crafted file: [`valid`]'s first position, then [`second_position`].
fn two_positions() -> (IndexFileExpect, Craft) {
    let def = IndexDef {
        id: IndexId::new(1),
        name: "two".to_owned(),
        table: TableId::ZERO,
        kind: nexdb_core::IndexKind::Bitmap {
            columns: vec![
                nexdb_core::BitmapColumn::plain(ColumnId::new(2)),
                nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(
                        nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap(),
                    ),
                },
            ],
        },
    };
    let expect = IndexFileExpect {
        def,
        data_types: vec![DataType::Text, DataType::Int64],
        column_slots: SLOTS,
        replay_from: Timestamp::new(6),
        max_codes: u32::MAX - 1,
    };
    let craft = Craft {
        position_count: 2,
        trailing: second_position(&[(0, &[0, 2]), (1, &[1, 2])], &[2], 1),
        footer_count: Some(4),
        ..valid()
    };
    (expect, craft)
}

/// Phase 24b item 6 (exit 4): a file of two positions reads both; X2 is the footer count
/// against the sum of the positions' value counts; X11 checks the position count and each
/// position's column, type and bands; X5 applies per position; the inversion's X9 and X10
/// apply per position.
#[test]
fn two_position_files_and_their_rules() {
    let (expect, craft) = two_positions();
    let loaded = read_craft(&craft, &expect).unwrap();
    assert_eq!(loaded.positions.len(), 2);
    assert_eq!(loaded.header.positions[1].column, ColumnId::new(1));
    assert_eq!(
        loaded.header.positions[1].bands,
        expect.def.bitmap_positions()[1].bands
    );
    assert_eq!(loaded.positions[1].values.len(), 2);
    let shared = || {
        crate::sync::Arc::new(crate::index::IndexShared::new(
            expect.def.clone(),
            vec![Value::Null, Value::Null],
        ))
    };
    let w =
        LoadedIndexWriter::from_loaded(shared(), std::sync::Arc::default(), u32::MAX - 1, loaded)
            .unwrap();
    w.check_rules(3);
    assert_eq!(w.image(3).unknown, vec![2]);
    // X2: the footer below position 0's count alone (rejected while the sum grows, before
    // position 1 is read), below the sum (seen at position 1) and above it (at the end).
    for (footer, reason) in [
        (
            1,
            "X2: value_count sum 2 at position 0 above footer count 1",
        ),
        (
            2,
            "X2: value_count sum 4 at position 1 above footer count 2",
        ),
        (5, "X2: value_count sum 4, footer count 5"),
    ] {
        let c = Craft {
            footer_count: Some(footer),
            ..craft.clone()
        };
        rejects(read_craft(&c, &expect), reason);
    }
    // X11: the count, and position 1's column and bands.
    let c = Craft {
        position_count: 1,
        trailing: Vec::new(),
        footer_count: None,
        ..craft.clone()
    };
    rejects(read_craft(&c, &expect), "X11: 1 positions, index 1 has 2");
    let c = Craft {
        trailing: second_position(&[(0, &[0, 2]), (1, &[1, 2])], &[2], 3),
        ..craft.clone()
    };
    rejects(read_craft(&c, &expect), "X11: position 1: column or type");
    let mut c = craft.clone();
    // The bound 1 replaced by 2 (its `Int64` payload after column, type, count and tag).
    c.trailing[4 + 1 + 1 + 1] = 2;
    rejects(read_craft(&c, &expect), "X11: position 1: bands");
    // X5 at position 1: a band above 1.
    let c = Craft {
        trailing: second_position(&[(0, &[0, 2]), (2, &[1, 2])], &[2], 1),
        ..craft.clone()
    };
    rejects(
        read_craft(&c, &expect),
        "X5: position 1: value 1 Int64(2) is not a band of 0..=1",
    );
    // Code review of item 6: the reader's rules at position 1. X6: three values where the
    // banded position has at most two (checked before they are decoded); X7: an empty chunk;
    // X8: a value's row and a row of D at or above `next_sequence`; X5: values out of order;
    // X11: position 1's type.
    for (values, dirty, footer, reason) in [
        (
            &[(0, &[0, 2][..]), (1, &[1, 2][..]), (2, &[][..])][..],
            &[2][..],
            5,
            "X6: position 1: 3 values above the code limit 2",
        ),
        (
            &[(0, &[][..]), (1, &[1, 2][..])][..],
            &[2][..],
            4,
            "X7: position 1: bitmap of value 0: chunk 0 empty",
        ),
        (
            &[(0, &[0, 5][..]), (1, &[1, 2][..])][..],
            &[2][..],
            4,
            "X8: position 1: bitmap of value 0: chunk 0 holds a row at or above next_sequence 3",
        ),
        (
            &[(0, &[0, 2][..]), (1, &[1, 2][..])][..],
            &[2, 7][..],
            4,
            "X8: position 1: D: chunk 0 holds a row at or above next_sequence 3",
        ),
        (
            &[(1, &[1, 2][..]), (0, &[0, 2][..])][..],
            &[2][..],
            4,
            "X5: position 1: value 1 not strictly ascending",
        ),
    ] {
        let c = Craft {
            trailing: second_position(values, dirty, 1),
            footer_count: Some(footer),
            ..craft.clone()
        };
        rejects(read_craft(&c, &expect), reason);
    }
    let mut c = craft.clone();
    c.trailing[4] = p0_type_tag(DataType::Text);
    rejects(read_craft(&c, &expect), "X11: position 1: column or type");
    // X10 across the positions (code review of item 6): `rows` 2 fits each position's own
    // bounds (position 0: 2 clean, 1 in D; position 1: 1 clean, 1 in D), but row 0, clean
    // with a bit at position 0, has neither a bit nor D at position 1.
    let c = Craft {
        rows: 2,
        trailing: second_position(&[(0, &[2]), (1, &[1, 2])], &[2], 1),
        ..craft.clone()
    };
    let loaded = read_craft(&c, &expect).unwrap();
    match LoadedIndexWriter::from_loaded(shared(), std::sync::Arc::default(), u32::MAX - 1, loaded)
    {
        Err(e) => assert!(e.starts_with("X10: position 1: row 0, clean"), "{e}"),
        Ok(_) => panic!("expected the cross-position X10"),
    }
    // X9 and X10 at position 1, in the inversion.
    for (values, dirty, reason) in [
        (
            &[(0, &[0, 1, 2][..]), (1, &[1, 2][..])][..],
            &[2][..],
            "X9: position 1: clean row 1",
        ),
        (
            &[(0, &[0][..]), (1, &[1][..])][..],
            &[][..],
            "X10: position 1: rows 3",
        ),
    ] {
        let c = Craft {
            trailing: second_position(values, dirty, 1),
            ..craft.clone()
        };
        let loaded = read_craft(&c, &expect).unwrap();
        match LoadedIndexWriter::from_loaded(
            shared(),
            std::sync::Arc::default(),
            u32::MAX - 1,
            loaded,
        ) {
            Err(e) => assert!(e.starts_with(reason), "{e}"),
            Ok(_) => panic!("expected {reason}"),
        }
    }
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
        let w: &mut IndexWriter = w.as_any_mut().downcast_mut().unwrap();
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
