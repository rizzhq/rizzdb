//! The engine-free fixture of the index file's decode tests (Phase 29c item 7): an index
//! definition, its shared state and crafted files with valid envelopes and CRCs. The decode
//! tests (`rizzdb-index`'s `file_tests`) and the engine's index-file tests
//! (`rizzdb-txn`'s `index_file_engine_tests.rs`, which pins that the fixture is the engine's
//! index state) share it.

#![allow(clippy::unwrap_used)]

use rizzdb_core::{ColumnId, DataType, IndexDef, IndexId, TableId, Value};
use rizzdb_log::codec::{Writer, Writer as TagWriter, put_data_type, put_value};
use rizzdb_log::files::{FileId, FileKind, FileRef, SmallFileWriter};
use rizzdb_log::{SimVfs, Vfs};
use roaring::RoaringBitmap;

/// The one-byte codec tag of a P0 data type (the index file's column type).
pub fn p0_type_tag(t: DataType) -> u8 {
    let mut w = TagWriter::new();
    put_data_type(&mut w, t);
    w.into_bytes()[0]
}

/// The fixture's table.
pub const T: TableId = TableId::ZERO;

/// The indexes: on `cat` (Int64), `tag` (Text), `flag` (Bool). Indexed columns are NOT NULL
/// (ADR 0008), so NULL index values are covered by `null_values_round_trip_and_replay`.
pub const INDEXES: [(IndexId, usize, DataType); 3] = [
    (IndexId::new(0), 1, DataType::Int64),
    (IndexId::new(1), 2, DataType::Text),
    (IndexId::new(2), 3, DataType::Bool),
];

/// The table's column slots.
pub const SLOTS: u32 = 4;

/// The file names in `vfs`, sorted (a reader's directory listing).
pub fn names(vfs: &SimVfs) -> Vec<String> {
    let mut names = vfs.list().unwrap();
    names.sort();
    names
}

/// The table of the engine-free fixture: `id`, `cat` (Int64), `tag` (Text), `flag` (Bool),
/// as the engine tests' table (Phase 29c, B18).
pub fn index_def(i: IndexId) -> IndexDef {
    let (_, column, _) = INDEXES[usize::try_from(i.get()).unwrap()];
    IndexDef {
        id: i,
        name: format!("i{column}"),
        table: T,
        kind: rizzdb_core::IndexKind::Bitmap {
            columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(
                column as u16,
            ))],
        },
    }
}

/// Index `i`'s shared state as the engine registers it (Phase 29c, B18: no engine; the engine
/// tests pin that the two agree).
pub fn shared(i: IndexId) -> rizzdb_base::sync::Arc<crate::shared::IndexShared> {
    rizzdb_base::sync::Arc::new(crate::shared::IndexShared::new(
        index_def(i),
        vec![Value::Null],
    ))
}

/// The body of a crafted file.
#[derive(Clone)]
pub struct Craft {
    /// `written_at`.
    pub written_at: u64,
    /// The index id.
    pub index: u32,
    /// The table id.
    pub table: u32,
    /// The table's `next_sequence`.
    pub next_sequence: u64,
    /// The position's column slot.
    pub column: u32,
    /// The position's data type tag.
    pub type_tag: u8,
    /// The table's column slots.
    pub schema_columns: u32,
    /// The root's `lower`.
    pub lower: u64,
    /// The root's row count.
    pub rows: u64,
    /// Phase 24b: `position_count` and the position's bounds (`band_count` is their number).
    pub position_count: u8,
    /// Bytes after `type_tag` (a decimal's precision and scale).
    pub type_extra: Vec<u8>,
    /// The position's band bounds.
    pub bounds: Vec<Value>,
    /// `None`: `values.len()`.
    pub value_count: Option<u32>,
    /// `(value, bitmap bytes)` in file order.
    pub values: Vec<(Value, Vec<u8>)>,
    /// D's bitmap bytes.
    pub dirty: Vec<u8>,
    /// Bytes after the body (rule X2).
    pub trailing: Vec<u8>,
    /// `None`: `value_count`.
    pub footer_count: Option<u64>,
}

/// A bitmap in the file's layout from `(key, values)` chunks.
pub fn bitmap(chunks: &[(u64, &[u32])]) -> Vec<u8> {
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

/// A bitmap in the file's layout from serialized chunks.
pub fn raw_bitmap(chunks: &[(u64, Vec<u8>)]) -> Vec<u8> {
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
pub fn valid() -> Craft {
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
    /// The body's bytes.
    pub fn body(&self) -> Vec<u8> {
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

    /// The value count the body declares.
    pub fn count(&self) -> u32 {
        self.value_count.unwrap_or(self.values.len() as u32)
    }

    /// Writes the file as id 7 with valid envelope and CRCs.
    pub fn write(&self, vfs: &SimVfs) -> FileRef {
        let mut f = SmallFileWriter::create(vfs, FileKind::Index, FileId(7)).unwrap();
        f.append(&self.body()).unwrap();
        f.finish(self.footer_count.unwrap_or(u64::from(self.count())))
            .unwrap()
    }
}
