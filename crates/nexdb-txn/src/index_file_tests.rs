//! Index file tests (Phase 14 item 4): round trips from random index histories, the decode
//! rules X1–X10 crafted with valid CRCs, truncations and bit flips, replay-exact apply and the
//! end-of-replay settle against a fresh build, and the settle paths' equivalence.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use nexdb_core::{ColumnDef, PartitionId, Row, RowId, TableDefInput};
use nexdb_log::SimVfs;
use nexdb_log::files::{HEADER_LEN, file_name};
use proptest::prelude::*;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use super::*;
use crate::index::{SettlePath, WriterImage, exact_root};
use crate::repr::RepId;
use crate::{Engine, EngineConfig, ReadTxn};

const T: TableId = TableId::ZERO;
/// The indexes: on `cat` (Int64), `tag` (Text), `flag` (Bool).
const INDEXES: [(IndexId, usize, DataType); 3] = [
    (IndexId::new(0), 1, DataType::Int64),
    (IndexId::new(1), 2, DataType::Text),
    (IndexId::new(2), 3, DataType::Bool),
];

fn engine(vfs: &std::sync::Arc<SimVfs>, work_batch: usize) -> Engine {
    let e = Engine::create(
        vfs.clone(),
        EngineConfig {
            stream_capacity: 8,
            work_batch,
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
        primary_key: ColumnId::ZERO,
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
                } else if let Some((rid, _)) = tx.get_by_pk(T, &Value::Int64(key)).unwrap() {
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
                for a in e.authorities() {
                    while a.prune(horizon, 2).more {}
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
        column: def.column,
        data_type,
        schema_columns: 4,
    }
}

fn expect(e: &Engine, i: IndexId, data_type: DataType, replay_from: Timestamp) -> IndexFileExpect {
    IndexFileExpect {
        def: e.index_state(i).unwrap().def.clone(),
        data_type,
        column_slots: 4,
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
    let rows = e.authority(T).unwrap().scan(ts).unwrap();
    let root = exact_root(
        ts,
        rows.iter()
            .map(|(id, row)| (id.sequence, &row.values()[column])),
    );
    let mut bitmaps: BTreeMap<Value, Vec<u64>> = BTreeMap::new();
    for (v, b) in root.bitmaps.iter() {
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
) -> Result<(IndexWriter, IndexFileHeader)> {
    IndexWriter::from_file(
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
    #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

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
    /// paths).
    #[test]
    fn replay_exact_then_settle_equals_a_fresh_build(
        seed in any::<u64>(),
        before in 0_usize..100,
        after in 0_usize..60,
    ) {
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
        prop_assert_eq!(records.len() as u64, ts.get() - at.get());
        let authority = e.authority(T).unwrap();
        for (&(i, column, data_type), (_, file, _)) in INDEXES.iter().zip(&persisted) {
            let expected = fresh_image(&e, column, ts, h.next_sequence);
            let mut images = Vec::new();
            for path in [SettlePath::Auto, SettlePath::Points, SettlePath::Scan] {
                let (mut w, _) = load(&e, &files, i, data_type, file, at).unwrap();
                for record in &records {
                    w.apply_replay(record);
                }
                w.check_rules(h.next_sequence);
                let settled = w.settle(&*authority, ts, work_batch, path).unwrap();
                prop_assert_eq!(settled.scanned, match path {
                    SettlePath::Points => false,
                    SettlePath::Scan => settled.resolved > 0,
                    SettlePath::Auto => settled.scanned,
                });
                w.check_rules(h.next_sequence);
                prop_assert_eq!(&w.image(h.next_sequence).bitmaps, &expected.bitmaps);
                let image = w.image(h.next_sequence);
                prop_assert_eq!(&image, &expected, "index {} path {:?}", i, path);
                images.push(image);
            }
            prop_assert_eq!(&images[1], &images[2], "settle paths agree");
        }
    }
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
        root.dirty.insert(seq);
        let extra = &values[((seq + 1) % 10_000) as usize];
        let mut b = root.bitmaps.get(extra).unwrap().clone();
        b.insert(seq);
        root.bitmaps.insert(extra.clone(), b);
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
            &root.bitmaps.get(v).unwrap().iter().collect::<Vec<_>>()
        );
    }
    assert_eq!(image.dirty_values, original_dirty);
    assert_eq!(image.unknown, root.dirty.iter().collect::<Vec<_>>());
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

// ---- Crafted files (valid CRCs): every rule X1–X10 ----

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
        type_tag: data_type_tag(DataType::Text),
        schema_columns: 4,
        lower: 4,
        rows: 3,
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
        w.u32(self.column);
        w.u8(self.type_tag);
        w.u32(self.schema_columns);
        w.u64(self.lower);
        w.u64(self.rows);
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
fn load_craft(e: &Engine, craft: &Craft) -> Result<(IndexWriter, IndexFileHeader)> {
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
        IndexWriter::from_file(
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
    // `rows` is the last fixed field before value_count: flip its high byte.
    bytes[HEADER_LEN + FIXED_LEN - 4 - 1] ^= 0x40;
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
        "X2: value_count 2, footer count 3",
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
            "X3: column or type",
        ),
        (
            Craft {
                column: 1 << 16 | 2,
                ..valid()
            },
            "X3: column or type",
        ),
        (
            Craft {
                type_tag: data_type_tag(DataType::Int64),
                ..valid()
            },
            "X3: column or type",
        ),
        (
            Craft {
                type_tag: 9,
                ..valid()
            },
            "X3: column or type",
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
    rejects(load_craft(&e, &c), "X5: value 1 not strictly ascending");
    let mut c = valid();
    c.values[1].0 = Value::text("a");
    rejects(load_craft(&e, &c), "X5: value 1 not strictly ascending");
    let mut c = valid();
    c.values[0].0 = Value::Int64(1);
    rejects(
        load_craft(&e, &c),
        "X5: value 0 Int64(1) is not of type Text",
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
    let result = IndexWriter::from_file(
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
    rejects(result, "X6: 2 values above the code limit 1");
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
    rejects(load_craft(&e, &c), "X7: bitmap of value 0: no chunk");
    let mut c = valid();
    c.next_sequence = 1 << 20;
    c.values[0].1 = bitmap(&[(1, &[0]), (1, &[2])]);
    rejects(load_craft(&e, &c), "X7: bitmap of value 0: chunk keys not");
    let mut c = valid();
    c.values[0].1 = bitmap(&[(0, &[0, 2]), (1, &[])]);
    rejects(load_craft(&e, &c), "X7: bitmap of value 0: chunk 1 empty");
    let mut c = valid();
    c.values[1].1 = raw_bitmap(&[(0, roaring(&[1, 2, 1 << 16]))]);
    rejects(
        load_craft(&e, &c),
        "X7: bitmap of value 1: chunk 0 holds 65536",
    );
    let mut c = valid();
    let mut bytes = roaring(&[1, 2]);
    bytes.push(0);
    c.values[1].1 = raw_bitmap(&[(0, bytes)]);
    rejects(
        load_craft(&e, &c),
        "X7: bitmap of value 1: chunk 0: Roaring bytes not consumed",
    );
    let mut c = valid();
    c.dirty = raw_bitmap(&[(0, vec![1, 2, 3, 4, 5])]);
    rejects(load_craft(&e, &c), "X7: D: chunk 0:");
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
        "X8: bitmap of value 0: chunk 0 holds a row at or above next_sequence 2",
    );
    let mut c = valid();
    c.dirty = bitmap(&[(0, &[2]), (1, &[0])]);
    rejects(load_craft(&e, &c), "X8: D: chunk 1");
    let mut c = valid();
    c.dirty = bitmap(&[(u64::MAX >> 15, &[0])]);
    rejects(load_craft(&e, &c), "X8: D:");
}

#[test]
fn x9_a_clean_row_has_at_most_one_bit() {
    let e = test_engine();
    let mut c = valid();
    c.dirty = bitmap(&[]);
    c.rows = 2;
    rejects(load_craft(&e, &c), "X9: clean row 2 has bits for");
}

#[test]
fn x10_the_row_count() {
    let e = test_engine();
    // Clean rows with a bit: 0 and 1; |D| = 1.
    rejects(
        load_craft(&e, &Craft { rows: 1, ..valid() }),
        "X10: rows 1 outside [2, 2 + |D| 1]",
    );
    rejects(
        load_craft(&e, &Craft { rows: 4, ..valid() }),
        "X10: rows 4 outside",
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
        primary_key: ColumnId::ZERO,
        storage: nexdb_core::TableStorage::Reference,
    };
    let index = IndexDef {
        id: IndexId::ZERO,
        name: "i".to_owned(),
        table: T,
        column: ColumnId::new(1),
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
                row_id: RowId::new(PartitionId::ZERO, seq),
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
    assert_eq!(shared.def.column, index.column);
    let (w, header) = IndexWriter::from_file(
        shared,
        e.index_stats.clone(),
        &vfs,
        &names(&vfs),
        &entry.file,
        &IndexFileExpect {
            def: index,
            data_type: DataType::Int64,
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
