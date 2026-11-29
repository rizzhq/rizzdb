//! Index file decode tests (Phase 14 item 4; Phase 29c, B18: without an engine, so they move
//! with the reader): the decode rules X1–X11 crafted with valid CRCs, truncations and bit
//! flips, a large file across read slices, and the loaded writer's inversion. The index's
//! shared state, header and expectation are built directly ([`shared`], [`header`],
//! [`expect`]). The tests that need an engine (round trips from random histories, replay and
//! settle against a fresh build or the authority) are in `index_file_engine_tests.rs`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use nexdb_core::{
    ColumnId, DataType, Error, IndexDef, IndexId, Result, Row, RowId, TableId, Timestamp, Value,
};
use nexdb_log::codec::{Writer, Writer as TagWriter, put_data_type, put_value};
use nexdb_log::files::{FileId, FileKind, FileRef, HEADER_LEN, SmallFileWriter, file_name};
use nexdb_log::{SimVfs, Vfs};
use roaring::RoaringBitmap;

use crate::index::check::exact_root;
use crate::index::writer::LoadedIndexWriter;
use nexdb_index::file::*;

/// The one-byte codec tag of a P0 data type (the index file's column type).
pub(super) fn p0_type_tag(t: DataType) -> u8 {
    let mut w = TagWriter::new();
    put_data_type(&mut w, t);
    w.into_bytes()[0]
}

pub(super) const T: TableId = TableId::ZERO;

/// The indexes: on `cat` (Int64), `tag` (Text), `flag` (Bool). Indexed columns are NOT NULL
/// (ADR 0008), so NULL index values are covered by `null_values_round_trip_and_replay`.
pub(super) const INDEXES: [(IndexId, usize, DataType); 3] = [
    (IndexId::new(0), 1, DataType::Int64),
    (IndexId::new(1), 2, DataType::Text),
    (IndexId::new(2), 3, DataType::Bool),
];

/// The table's column slots.
pub(super) const SLOTS: u32 = 4;

pub(super) fn names(vfs: &SimVfs) -> Vec<String> {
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
pub(super) fn shared(i: IndexId) -> nexdb_base::sync::Arc<nexdb_index::shared::IndexShared> {
    nexdb_base::sync::Arc::new(nexdb_index::shared::IndexShared::new(
        index_def(i),
        vec![Value::Null],
    ))
}

/// The header a checkpoint writes for index `i` (`written_at` 0; the tests that write one
/// set it).
fn header(i: IndexId, data_type: DataType, next_sequence: u64) -> IndexFileHeader {
    let def = index_def(i);
    IndexFileHeader {
        written_at: Timestamp::ZERO,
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

/// What recovery expects of index `i`'s file at `replay_from`.
fn expect(i: IndexId, data_type: DataType, replay_from: Timestamp) -> IndexFileExpect {
    IndexFileExpect {
        def: index_def(i),
        data_types: vec![data_type],
        column_slots: SLOTS,
        replay_from,
        max_codes: u32::MAX - 1,
    }
}

/// Loads `file` as index `i`'s file at `replay_from`.
fn load(
    files: &SimVfs,
    i: IndexId,
    data_type: DataType,
    file: &FileRef,
    replay_from: Timestamp,
) -> Result<(LoadedIndexWriter, IndexFileHeader)> {
    LoadedIndexWriter::from_file(
        shared(i),
        std::sync::Arc::default(),
        files,
        &names(files),
        file,
        &expect(i, data_type, replay_from),
    )
}

/// Loads `craft` as index 1's file at `replay_from` 6.
pub(super) fn load_craft(craft: &Craft) -> Result<(LoadedIndexWriter, IndexFileHeader)> {
    let files = SimVfs::new(3);
    let file = craft.write(&files);
    load(
        &files,
        IndexId::new(1),
        DataType::Text,
        &file,
        Timestamp::new(6),
    )
}

/// A large index (10 000 values of 150-byte text, 20 000 rows, a D with extra bits): the body
/// spans several read slices and values; round trip by value.
#[test]
fn a_large_index_file_round_trips_across_read_slices() {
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
        nexdb_index::root::position_mut(&mut root.positions, 0)
            .dirty
            .insert(seq);
        let extra = &values[((seq + 1) % 10_000) as usize];
        let mut b = root.position(0).bitmaps.get(extra).unwrap().clone();
        b.insert(seq);
        nexdb_index::root::position_mut(&mut root.positions, 0)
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
        ..header(i, data_type, 20_000)
    };
    let file = write_index_file(&files, FileId(9), &header, &root).unwrap();
    assert!(file.len > READ_SLICE as u64, "{} bytes", file.len);
    let (w, _) = load(&files, i, data_type, &file, Timestamp::new(6)).unwrap();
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
pub(super) struct Craft {
    pub(super) written_at: u64,
    pub(super) index: u32,
    pub(super) table: u32,
    pub(super) next_sequence: u64,
    pub(super) column: u32,
    pub(super) type_tag: u8,
    pub(super) schema_columns: u32,
    pub(super) lower: u64,
    pub(super) rows: u64,
    /// Phase 24b: `position_count` and the position's bounds (`band_count` is their number).
    pub(super) position_count: u8,
    /// Bytes after `type_tag` (a decimal's precision and scale).
    pub(super) type_extra: Vec<u8>,
    pub(super) bounds: Vec<Value>,
    /// `None`: `values.len()`.
    pub(super) value_count: Option<u32>,
    pub(super) values: Vec<(Value, Vec<u8>)>,
    pub(super) dirty: Vec<u8>,
    pub(super) trailing: Vec<u8>,
    /// `None`: `value_count`.
    pub(super) footer_count: Option<u64>,
}

/// A bitmap in the file's layout from `(key, values)` chunks.
pub(super) fn bitmap(chunks: &[(u64, &[u32])]) -> Vec<u8> {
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
pub(super) fn valid() -> Craft {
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
    pub(super) fn write(&self, vfs: &SimVfs) -> FileRef {
        let mut f = SmallFileWriter::create(vfs, FileKind::Index, FileId(7)).unwrap();
        f.append(&self.body()).unwrap();
        f.finish(self.footer_count.unwrap_or(u64::from(self.count())))
            .unwrap()
    }
}

#[track_caller]
pub(super) fn rejects<T>(result: Result<T>, reason: &str) {
    match result {
        Err(Error::CheckpointCorrupted { reason: r, .. }) => {
            assert!(r.starts_with(reason), "expected {reason:?}, got {r:?}");
        }
        Err(e) => panic!("expected {reason:?}, got {e:?}"),
        Ok(_) => panic!("expected {reason:?}, the file loaded"),
    }
}

#[test]
fn the_crafted_base_file_loads() {
    let (w, header) = load_craft(&valid()).unwrap();
    assert_eq!(header.written_at, Timestamp::new(5));
    w.check_rules(3);
    let image = w.image(3);
    assert_eq!(image.unknown, vec![2]);
    assert_eq!(image.latest.len(), 2);
}

#[test]
fn x1_envelope_and_file_reference() {
    let files = SimVfs::new(3);
    let file = valid().write(&files);
    let expect = expect(IndexId::new(1), DataType::Text, Timestamp::new(6));
    let open = |file: &FileRef, names: &[String]| {
        LoadedIndexWriter::from_file(
            shared(IndexId::new(1)),
            std::sync::Arc::default(),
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
    rejects(
        load_craft(&Craft {
            trailing: vec![0],
            ..valid()
        }),
        "X2: 1 trailing body bytes",
    );
    rejects(
        load_craft(&Craft {
            footer_count: Some(3),
            ..valid()
        }),
        "X2: value_count sum 2, footer count 3",
    );
    let mut cut = valid();
    cut.values.truncate(1);
    cut.value_count = Some(2);
    cut.dirty.clear();
    rejects(load_craft(&cut), "X2: body ends inside value 1");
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
        rejects(load_craft(&craft), reason);
    }
}

#[test]
fn x4_points() {
    rejects(
        load_craft(&Craft {
            written_at: 7,
            lower: 7,
            ..valid()
        }),
        "X4: written_at 7 above replay_from 6",
    );
    rejects(
        load_craft(&Craft {
            lower: 6,
            ..valid()
        }),
        "X4: lower 6 above written_at 5",
    );
    // written_at < replay_from (a raised entry) and lower = written_at are valid.
    load_craft(&Craft {
        lower: 5,
        ..valid()
    })
    .unwrap();
}

#[test]
fn x5_values_ascending_and_typed() {
    let mut c = valid();
    c.values.swap(0, 1);
    rejects(
        load_craft(&c),
        "X5: position 0: value 1 not strictly ascending",
    );
    let mut c = valid();
    c.values[1].0 = Value::text("a");
    rejects(
        load_craft(&c),
        "X5: position 0: value 1 not strictly ascending",
    );
    let mut c = valid();
    c.values[0].0 = Value::Int64(1);
    rejects(
        load_craft(&c),
        "X5: position 0: value 0 Int64(1) is not of type Text",
    );
    // NULL is allowed (ADR 0008) and sorts first.
    let mut c = valid();
    c.values.insert(0, (Value::Null, bitmap(&[(0, &[2])])));
    load_craft(&c).unwrap();
    // An undecodable value.
    let mut c = valid();
    c.values.clear();
    c.value_count = Some(1);
    c.dirty = vec![9];
    rejects(load_craft(&c), "X5: value 0: invalid value tag 9");
}

#[test]
fn x6_the_code_limit_is_checked_before_interning() {
    let files = SimVfs::new(3);
    let file = valid().write(&files);
    let result = LoadedIndexWriter::from_file(
        shared(IndexId::new(1)),
        std::sync::Arc::default(),
        &files,
        &names(&files),
        &file,
        &IndexFileExpect {
            max_codes: 1,
            ..expect(IndexId::new(1), DataType::Text, Timestamp::new(6))
        },
    );
    rejects(result, "X6: position 0: 2 values above the code limit 1");
}

/// Phase 24b (exit 4): rule X11, the positions against the definition (one position read).
#[test]
fn x11_positions_columns_types_and_bands() {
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
        rejects(load_craft(&craft), reason);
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
        load_craft(&c),
        "X7: position 0: bitmap of value 0: no chunk",
    );
    let mut c = valid();
    c.next_sequence = 1 << 20;
    c.values[0].1 = bitmap(&[(1, &[0]), (1, &[2])]);
    rejects(
        load_craft(&c),
        "X7: position 0: bitmap of value 0: chunk keys not",
    );
    let mut c = valid();
    c.values[0].1 = bitmap(&[(0, &[0, 2]), (1, &[])]);
    rejects(
        load_craft(&c),
        "X7: position 0: bitmap of value 0: chunk 1 empty",
    );
    let mut c = valid();
    c.values[1].1 = raw_bitmap(&[(0, roaring(&[1, 2, 1 << 16]))]);
    rejects(
        load_craft(&c),
        "X7: position 0: bitmap of value 1: chunk 0 holds 65536",
    );
    let mut c = valid();
    let mut bytes = roaring(&[1, 2]);
    bytes.push(0);
    c.values[1].1 = raw_bitmap(&[(0, bytes)]);
    rejects(
        load_craft(&c),
        "X7: position 0: bitmap of value 1: chunk 0: Roaring bytes not consumed",
    );
    let mut c = valid();
    c.dirty = raw_bitmap(&[(0, vec![1, 2, 3, 4, 5])]);
    rejects(load_craft(&c), "X7: position 0: D: chunk 0:");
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
            load_craft(&c),
            &format!("X7: position 0: bitmap of value 0: chunk 0{reason}"),
        );
        let mut c = valid();
        c.dirty = raw_bitmap(&[(0, bytes)]);
        rejects(
            load_craft(&c),
            &format!("X7: position 0: D: chunk 0{reason}"),
        );
    }
    // One run container of key 0 holding row 2: a valid D.
    let mut c = valid();
    c.dirty = raw_bitmap(&[(0, roaring_runs(&[(0, 2, 0)]))]);
    let (w, _) = load_craft(&c).unwrap();
    assert_eq!(w.image(3).unknown, vec![2]);
}

/// L2 (code review of item 4): a crafted file naming a row at `2^40` (below its own
/// `next_sequence`, so X8 passes) costs one latest-value page, not pages up to it.
#[test]
fn a_row_far_above_the_others_costs_one_page() {
    let far = 1_u64 << 40;
    let mut c = valid();
    c.next_sequence = far + 1;
    c.dirty = bitmap(&[(0, &[2]), (far >> 16, &[0])]);
    let (w, _) = load_craft(&c).unwrap();
    let heap = w.heap_bytes();
    assert!(heap < 64 * 1024, "{heap} heap bytes");
}

/// Code review of item 6, L7: a value whose bitmap emptied and is set again goes into the
/// value map as the interned value (one `Arc<str>`, the one `heap_bytes` counts), not the
/// record's copy: `check_rules` asserts every key shares its string with its code's value.
#[test]
fn a_re_added_value_is_the_interned_one() {
    let craft = Craft {
        values: vec![
            (Value::text("a"), bitmap(&[(0, &[0])])),
            (Value::text("b"), bitmap(&[(0, &[1, 2])])),
        ],
        dirty: bitmap(&[]),
        ..valid()
    };
    let (mut w, _) = load_craft(&craft).unwrap();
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

#[test]
fn x8_rows_below_next_sequence() {
    rejects(
        load_craft(&Craft {
            next_sequence: 2,
            ..valid()
        }),
        "X8: position 0: bitmap of value 0: chunk 0 holds a row at or above next_sequence 2",
    );
    let mut c = valid();
    c.dirty = bitmap(&[(0, &[2]), (1, &[0])]);
    rejects(load_craft(&c), "X8: position 0: D: chunk 1");
    let mut c = valid();
    c.dirty = bitmap(&[(u64::MAX >> 15, &[0])]);
    rejects(load_craft(&c), "X8: position 0: D:");
}

#[test]
fn x9_a_clean_row_has_at_most_one_bit() {
    let mut c = valid();
    c.dirty = bitmap(&[]);
    c.rows = 2;
    rejects(load_craft(&c), "X9: position 0: clean row 2 has bits for");
}

#[test]
fn x10_the_row_count() {
    // Clean rows with a bit: 0 and 1; |D| = 1.
    rejects(
        load_craft(&Craft { rows: 1, ..valid() }),
        "X10: position 0: rows 1 outside [2, 2 + |D| 1]",
    );
    rejects(
        load_craft(&Craft { rows: 4, ..valid() }),
        "X10: position 0: rows 4 outside",
    );
    load_craft(&Craft { rows: 2, ..valid() }).unwrap();
}

/// Every truncation and every single-bit flip of a valid file is rejected (exit criterion 1).
#[test]
fn every_truncation_and_bit_flip_is_rejected() {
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
        nexdb_base::sync::Arc::new(nexdb_index::shared::IndexShared::new(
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
