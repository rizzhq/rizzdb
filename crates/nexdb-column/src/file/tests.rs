//! Segment file tests (Phase 14 test plan, "Segment file"; exit criterion 1, segment part):
//! round trips from roots with deltas and from built segments of every type, every truncation
//! and every bit flip, and each decode rule S1–S12 violated by a crafted file with valid CRCs.

use std::sync::Arc;

use nexdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Error, IndexDef, IndexId, ProjectionDef,
    ProjectionId, Row, RowId, TableDef, TableId, Timestamp, TxnId, Value,
};
use nexdb_log::files::{FileId, FileKind, FileRef, file_name};
use nexdb_log::manifest::{DerivedState, RepKey};
use nexdb_log::sim::SimVfs;
use nexdb_log::testing::{FixtureBuilder, model_at};
use nexdb_log::vfs::Vfs;
use nexdb_log::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, RowMutation};
use proptest::prelude::*;

use super::*;
use crate::log::{CHUNK_ENTRIES, DeltaWriter};
use crate::segment::tests::{TYPES, builder_rows};
use crate::view::DeltaRoot;
use crate::view::tests::{commits, id, row, segment_at, ts};

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// A header for `types` with column ids 1, 3, 5, … and 12 table slots.
fn header(
    types: &[DataType],
    block_rows: u32,
    written_at: u64,
    next_sequence: u64,
) -> SegmentFileHeader {
    SegmentFileHeader {
        written_at: Timestamp::new(written_at),
        projection: ProjectionId::new(3),
        table: TableId::new(7),
        columns: types
            .iter()
            .enumerate()
            .map(|(i, t)| (ColumnId::new(2 * i as u16 + 1), *t))
            .collect(),
        schema_columns: 12,
        block_rows,
        next_sequence,
    }
}

fn root_of(segment: Segment) -> DeltaRoot {
    DeltaWriter::new(Arc::new(segment), 1, CHUNK_ENTRIES, CHUNK_ENTRIES).root()
}

fn write(
    vfs: &SimVfs,
    id: u64,
    h: &SegmentFileHeader,
    root: &DeltaRoot,
) -> (FileRef, SegmentWriteStats) {
    write_segment_file(vfs, FileId(id), h, root).unwrap()
}

fn load(vfs: &SimVfs, r: &FileRef, expect: &SegmentFileExpect, t0: u64) -> Result<LoadedSegment> {
    load_segment_file(vfs, &vfs.list().unwrap(), r, expect, Timestamp::new(t0))
}

fn reason(e: Error) -> String {
    match e {
        Error::CheckpointCorrupted { reason, .. } => reason,
        other => panic!("expected CheckpointCorrupted, got {other:?}"),
    }
}

/// The rows a cursor yields (chunks may be short or empty before the end).
fn cursor_rows(root: &DeltaRoot, at: Timestamp) -> Vec<(RowId, Vec<Value>)> {
    let mut c = root.merge_cursor(at);
    let mut out = Vec::new();
    while !c.is_done() {
        out.extend(c.next_chunk(7));
    }
    out
}

fn rows_of(seg: &Segment) -> Vec<(RowId, Vec<Value>)> {
    (0..seg.len())
        .map(|i| (seg.row_id(i), seg.row(i)))
        .collect()
}

fn read(vfs: &SimVfs, r: &FileRef) -> Vec<u8> {
    vfs.open(&file_name(r.id, FileKind::Segment))
        .unwrap()
        .read_all()
        .unwrap()
}

/// Writes `bytes` as `<id>.seg` (replacing it) and returns the reference to it.
fn put(vfs: &SimVfs, id: u64, bytes: &[u8]) -> FileRef {
    let name = file_name(FileId(id), FileKind::Segment);
    if vfs.list().unwrap().contains(&name) {
        vfs.overwrite(&name, bytes.to_vec());
    } else {
        let mut f = vfs.create(&name).unwrap();
        f.append(bytes).unwrap();
        f.sync().unwrap();
    }
    let n = bytes.len();
    FileRef {
        id: FileId(id),
        len: n as u64,
        footer_crc: u32::from_le_bytes(bytes[n - 4..].try_into().unwrap()),
    }
}

/// A file of `id` with these blocks (CRCs included) and meta bytes, its footer valid.
fn file_bytes(id: u64, blocks: &[Vec<u8>], meta: &[u8]) -> Vec<u8> {
    let mut out = encode_header(FileKind::Segment, FileId(id)).to_vec();
    for b in blocks {
        out.extend_from_slice(b);
    }
    let footer = Footer {
        meta_offset: out.len() as u64,
        meta_len: meta.len() as u64,
        meta_crc: crc32c::crc32c(meta),
    };
    out.extend_from_slice(meta);
    out.extend_from_slice(&footer.encode());
    out
}

/// Sets the block entries' offsets and lengths from `blocks`.
fn layout(meta: &mut Meta, blocks: &[Vec<u8>]) {
    let mut at = HEADER_LEN as u64;
    for (e, b) in meta.blocks.iter_mut().zip(blocks) {
        e.offset = at;
        e.len = b.len() as u32;
        at += b.len() as u64;
    }
}

/// Edits footer bytes 0..28 and recomputes the footer CRC.
fn refooter(bytes: &mut [u8], edit: impl FnOnce(&mut [u8])) {
    let n = bytes.len();
    let footer = &mut bytes[n - SEGMENT_FOOTER_LEN..];
    edit(&mut footer[..28]);
    let crc = crc32c::crc32c(&footer[..28]);
    footer[28..].copy_from_slice(&crc.to_le_bytes());
}

fn with_crc(mut body: Vec<u8>) -> Vec<u8> {
    let crc = crc32c::crc32c(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    body
}

fn block_bytes(b: &Block) -> Vec<u8> {
    let mut out = Vec::new();
    encode_block(&mut out, b).unwrap();
    out
}

/// A valid file's meta and raw blocks.
fn parts(vfs: &SimVfs, r: &FileRef) -> (Meta, Vec<Vec<u8>>) {
    let bytes = read(vfs, r);
    let (footer, _) = Footer::decode(&bytes[bytes.len() - SEGMENT_FOOTER_LEN..]).unwrap();
    let at = footer.meta_offset as usize;
    let meta = Meta::parse(&bytes[at..at + footer.meta_len as usize]).unwrap();
    let blocks = meta
        .blocks
        .iter()
        .map(|e| bytes[e.offset as usize..(e.offset + u64::from(e.len)) as usize].to_vec())
        .collect();
    (meta, blocks)
}

// ---------------------------------------------------------------------------------------------
// Round trips
// ---------------------------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..nexdb_model::seed::proptest_config() })]

    /// Written from a root (segment ⊕ delta at a random `ts`), loaded: the rows are the root's
    /// rows at `written_at`, and the segment equals the one built from them.
    #[test]
    fn written_from_a_root_round_trips(
        base in prop::collection::vec(row("[a-d]{0,2}"), 0..60),
        history in commits(),
        block in prop_oneof![Just(1usize), Just(3), Just(8), Just(1024)],
        at in 0u64..40,
        later in 0u64..3,
    ) {
        let segment = segment_at(5, base, block);
        let mut writer = DeltaWriter::new(segment, 1, 4, 4);
        for (i, commit) in history.iter().enumerate() {
            for (row, version) in commit {
                writer.append(id(*row), ts(6 + i as u64), version.as_deref());
            }
        }
        let root = writer.root();
        let at = (5 + at).min(5 + history.len() as u64);
        let expected = cursor_rows(&root, ts(at));
        let h = header(&TYPES, block as u32, at, 200);
        let vfs = SimVfs::new(0);
        let (r, stats) = write(&vfs, 9, &h, &root);
        let loaded = load(&vfs, &r, &h.expect(), at + later).unwrap();
        let built = Segment::build(ts(at + later), &TYPES, block, expected.clone());
        prop_assert_eq!(rows_of(&loaded.segment), expected.clone());
        prop_assert_eq!(&loaded.segment, &built);
        prop_assert_eq!(&loaded.header, &h);
        prop_assert_eq!(stats.rows, expected.len() as u64);
        prop_assert_eq!(stats.blocks, built.block_count() as u64);
        prop_assert_eq!(stats.bytes, r.len);
        prop_assert_eq!(stats.passes, 2);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 12, ..nexdb_model::seed::proptest_config() })]

    /// Every type, Text with duplicates, NULLs, empty and 64 KiB strings; 0, 1, 1 023–1 025,
    /// up to 2 500 and 10 000 rows; row ids with gaps up to 2^40.
    #[test]
    fn segments_of_every_type_round_trip(
        rows in builder_rows(),
        block in prop_oneof![Just(1usize), Just(4), Just(1024)],
    ) {
        let seg = Segment::build(ts(9), &TYPES, block, rows);
        let next = if seg.is_empty() { 1 } else { seg.row_id(seg.len() - 1).sequence + 1 };
        let h = header(&TYPES, block as u32, 9, next);
        let vfs = SimVfs::new(0);
        let (r, _) = write(&vfs, 4, &h, &root_of(seg.clone()));
        let loaded = load(&vfs, &r, &h.expect(), 9).unwrap();
        prop_assert_eq!(&loaded.segment, &seg);
    }

    /// Every truncation and every single-bit flip is rejected, by the rule of the region hit:
    /// a truncation by S1 (length), a flip in the header by S2, in a block by S9 (its CRC), in
    /// the meta region by S3 (meta CRC), in the footer by S1.
    #[test]
    fn truncations_and_bit_flips_are_rejected(
        rows in prop::collection::vec(row("[a-c]{0,2}"), 0..10),
        block in prop_oneof![Just(2usize), Just(4)],
    ) {
        let seg = segment_at(1, rows, block);
        let h = header(&TYPES, block as u32, 1, 100);
        let vfs = SimVfs::new(0);
        let (r, _) = write(&vfs, 5, &h, &root_of((*seg).clone()));
        let good = read(&vfs, &r);
        let (footer, _) = Footer::decode(&good[good.len() - 32..]).unwrap();
        let name = file_name(r.id, FileKind::Segment);
        for cut in 0..good.len() {
            vfs.overwrite(&name, good[..cut].to_vec());
            let why = reason(load(&vfs, &r, &h.expect(), 1).unwrap_err());
            prop_assert!(why.starts_with("S1: length"), "cut {}: {}", cut, why);
        }
        for bit in 0..good.len() * 8 {
            let mut bad = good.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            vfs.overwrite(&name, bad);
            let why = reason(load(&vfs, &r, &h.expect(), 1).unwrap_err());
            let at = (bit / 8) as u64;
            let rule = if at < 16 {
                "S2: "
            } else if at < footer.meta_offset {
                "S9: "
            } else if at < good.len() as u64 - 32 {
                "S3: meta CRC"
            } else {
                "S1: "
            };
            prop_assert!(why.starts_with(rule), "bit {}: {} (expected {})", bit, why, rule);
        }
    }
}

#[test]
fn empty_and_one_row_segments_round_trip() {
    let vfs = SimVfs::new(0);
    for (i, n) in [0usize, 1].into_iter().enumerate() {
        let rows = (0..n)
            .map(|k| {
                (
                    id(k as u64 * 3),
                    vec![
                        Value::Int64(-7),
                        Value::text(""),
                        Value::Null,
                        Value::Bool(true),
                        Value::Null,
                    ],
                )
            })
            .collect();
        let seg = Segment::build(ts(2), &TYPES, 1024, rows);
        let h = header(&TYPES, 1024, 2, 10);
        let (r, stats) = write(&vfs, 20 + i as u64, &h, &root_of(seg.clone()));
        assert_eq!((stats.rows, stats.blocks), (n as u64, n as u64));
        assert_eq!(
            load(&vfs, &r, &h.expect(), 5).unwrap().segment,
            Segment::build(ts(5), &TYPES, 1024, rows_of(&seg))
        );
    }
}

/// A projection without `Text` columns is written in one pass.
#[test]
fn one_pass_without_text_columns() {
    let types = [DataType::Int64, DataType::Bool];
    let rows: Vec<(RowId, Vec<Value>)> = (0..2_000u64)
        .map(|k| {
            (
                id(k),
                vec![Value::Int64(k as i64 % 13), Value::Bool(k % 3 == 0)],
            )
        })
        .collect();
    let seg = Segment::build(ts(4), &types, 1024, rows);
    let h = header(&types, 1024, 4, 2_000);
    let vfs = SimVfs::new(0);
    let (r, stats) = write(&vfs, 2, &h, &root_of(seg.clone()));
    assert_eq!((stats.passes, stats.dict_values, stats.blocks), (1, 0, 2));
    assert_eq!(load(&vfs, &r, &h.expect(), 4).unwrap().segment, seg);
}

// ---------------------------------------------------------------------------------------------
// Decode rules, each violated by a crafted file with valid CRCs
// ---------------------------------------------------------------------------------------------

const BASE_TYPES: [DataType; 3] = [DataType::Int64, DataType::Text, DataType::Bool];

/// Ten rows at sequences 0, 2, …, 18 in blocks of 4, 4, 2, with NULLs in every column.
fn base_segment() -> Segment {
    let names = ["b", "a", "c", "a", "d"];
    let rows = (0..10u64)
        .map(|k| {
            let int = if k == 1 {
                Value::Null
            } else {
                Value::Int64(k as i64 * 5 - 20)
            };
            let text = if k == 6 {
                Value::Null
            } else {
                Value::text(names[k as usize % 5])
            };
            let flag = if k == 3 {
                Value::Null
            } else {
                Value::Bool(k % 2 == 0)
            };
            (id(2 * k), vec![int, text, flag])
        })
        .collect();
    Segment::build(ts(1), &BASE_TYPES, 4, rows)
}

/// The crafting bench: the base file's parts and a fresh id per crafted file.
struct Bench {
    vfs: SimVfs,
    h: SegmentFileExpect,
    meta: Meta,
    blocks: Vec<Vec<u8>>,
    decoded: Vec<Block>,
    next_id: u64,
}

impl Bench {
    fn new() -> Self {
        let vfs = SimVfs::new(0);
        let seg = base_segment();
        let h = header(&BASE_TYPES, 4, 1, 100);
        let (r, _) = write(&vfs, 1, &h, &root_of(seg.clone()));
        assert_eq!(load(&vfs, &r, &h.expect(), 1).unwrap().segment, seg);
        let (meta, blocks) = parts(&vfs, &r);
        // The file's blocks are the in-memory blocks' encoding.
        let decoded = seg.blocks().to_vec();
        for (raw, b) in blocks.iter().zip(&decoded) {
            assert_eq!(*raw, block_bytes(b));
        }
        Self {
            vfs,
            h: h.expect(),
            meta,
            blocks,
            decoded,
            next_id: 100,
        }
    }

    /// Loads a file of these bytes (written under a fresh id) against the base header at
    /// `t0` 1, and returns the failure's reason.
    fn reject_bytes(&mut self, bytes: impl FnOnce(u64) -> Vec<u8>) -> String {
        self.next_id += 1;
        let id = self.next_id;
        let r = put(&self.vfs, id, &bytes(id));
        reason(load(&self.vfs, &r, &self.h, 1).expect_err("crafted file accepted"))
    }

    /// A file of `meta` (with `meta_extra` appended) and `blocks`; `fix` sets the block
    /// layout from the blocks.
    fn reject(
        &mut self,
        mut meta: Meta,
        blocks: Vec<Vec<u8>>,
        fix: bool,
        meta_extra: &[u8],
    ) -> String {
        if fix {
            layout(&mut meta, &blocks);
        }
        let mut m = meta.encode();
        m.extend_from_slice(meta_extra);
        self.reject_bytes(|id| file_bytes(id, &blocks, &m))
    }

    /// The base meta with `edit` applied, blocks unchanged.
    fn reject_meta(&mut self, edit: impl FnOnce(&mut Meta)) -> String {
        let mut meta = self.meta.clone();
        edit(&mut meta);
        let blocks = self.blocks.clone();
        self.reject(meta, blocks, false, &[])
    }

    /// The base file with decoded block `b` edited and re-encoded (CRC valid), layout fixed.
    fn reject_block(&mut self, b: usize, edit: impl FnOnce(&mut Block)) -> String {
        let mut blocks = self.blocks.clone();
        let mut block = self.decoded[b].clone();
        edit(&mut block);
        blocks[b] = block_bytes(&block);
        let meta = self.meta.clone();
        self.reject(meta, blocks, true, &[])
    }

    /// The base file with the raw body of block `b` edited, its CRC recomputed, layout fixed.
    fn reject_raw_block(&mut self, b: usize, edit: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut blocks = self.blocks.clone();
        let mut body = blocks[b][..blocks[b].len() - 4].to_vec();
        edit(&mut body);
        blocks[b] = with_crc(body);
        let meta = self.meta.clone();
        self.reject(meta, blocks, true, &[])
    }
}

fn assert_rule(why: &str, prefix: &str) {
    assert!(why.starts_with(prefix), "expected `{prefix}…`, got `{why}`");
}

#[test]
fn s1_file_ref_checks() {
    let mut b = Bench::new();
    let good = file_bytes(1, &b.blocks, &b.meta.encode());
    let r = put(&b.vfs, 2, &file_bytes(2, &b.blocks, &b.meta.encode()));
    let names = b.vfs.list().unwrap();
    let missing = FileRef {
        id: FileId(77),
        ..r
    };
    let lfail =
        |r: &FileRef| reason(load_segment_file(&b.vfs, &names, r, &b.h, ts(1)).unwrap_err());
    assert_rule(&lfail(&missing), "S1: file missing");
    // Present on disk but not in the listing.
    assert_rule(
        &reason(load_segment_file(&b.vfs, &[], &r, &b.h, ts(1)).unwrap_err()),
        "S1: file missing",
    );
    assert_rule(
        &lfail(&FileRef {
            len: r.len + 1,
            ..r
        }),
        "S1: length",
    );
    assert_rule(
        &lfail(&FileRef {
            footer_crc: r.footer_crc ^ 1,
            ..r
        }),
        "S1: footer CRC does not match the manifest",
    );
    // Footer magic and reserved bytes, with a valid footer CRC.
    let (blocks, meta) = (b.blocks.clone(), b.meta.encode());
    let why = b.reject_bytes(|id| {
        let mut bytes = file_bytes(id, &blocks, &meta);
        refooter(&mut bytes, |f| f[24] = b'X');
        bytes
    });
    assert_rule(&why, "S1: footer magic");
    let why = b.reject_bytes(|id| {
        let mut bytes = file_bytes(id, &blocks, &meta);
        refooter(&mut bytes, |f| f[21] = 1);
        bytes
    });
    assert_rule(&why, "S1: footer reserved bytes");
    // Shorter than header and footer.
    let why = b.reject_bytes(|_| good[good.len() - 40..].to_vec());
    assert_rule(&why, "S1: shorter than header and footer");
}

#[test]
fn s2_header_magic_and_id() {
    let mut b = Bench::new();
    let (blocks, meta) = (b.blocks.clone(), b.meta.encode());
    // A file copied under another id's name: everything but the header id is valid.
    let why = b.reject_bytes(|_| file_bytes(1, &blocks, &meta));
    assert_rule(&why, "S2: header id 1 does not match the file id");
    let why = b.reject_bytes(|id| {
        let mut bytes = file_bytes(id, &blocks, &meta);
        bytes[2] = b'X';
        bytes
    });
    assert_rule(&why, "S2: header magic");
}

#[test]
fn s3_meta_region_layout_and_crc() {
    let mut b = Bench::new();
    let (blocks, meta) = (b.blocks.clone(), b.meta.encode());
    // meta_offset moved by one: meta_offset + meta_len ≠ len − 32, a byte outside every CRC.
    let why = b.reject_bytes(|id| {
        let mut bytes = file_bytes(id, &blocks, &meta);
        refooter(&mut bytes, |f| f[0] += 1);
        bytes
    });
    assert_rule(&why, "S3: meta region layout");
    let why = b.reject_bytes(|id| {
        let mut bytes = file_bytes(id, &blocks, &meta);
        refooter(&mut bytes, |f| f[0] = 3);
        bytes
    });
    assert_rule(&why, "S3: meta region layout");
    let why = b.reject_bytes(|id| {
        let mut bytes = file_bytes(id, &blocks, &meta);
        refooter(&mut bytes, |f| f[16] ^= 1);
        bytes
    });
    assert_rule(&why, "S3: meta CRC");
}

#[test]
fn s4_meta_consumed_and_representation() {
    let mut b = Bench::new();
    let (meta, blocks) = (b.meta.clone(), b.blocks.clone());
    assert_rule(
        &b.reject(meta, blocks, false, &[0]),
        "S4: meta: 1 trailing bytes",
    );
    let (meta, blocks) = (b.meta.clone(), b.blocks.clone());
    // A has_values byte of 2 in the last zone (the meta region ends with its min and max).
    let mut m = meta.encode();
    let last = b.meta.blocks.last().unwrap().zones.last().unwrap().clone();
    assert!(last.values.is_some());
    let tail = {
        let mut w = Writer::new();
        put_value(&mut w, &last.values.as_ref().unwrap().0);
        put_value(&mut w, &last.values.as_ref().unwrap().1);
        w.into_bytes().len()
    };
    let at = m.len() - tail - 1;
    assert_eq!(m[at], 1);
    m[at] = 2;
    assert_rule(
        &b.reject_bytes(|id| file_bytes(id, &blocks, &m)),
        "S4: meta: has_values 2",
    );
    assert_rule(
        &b.reject_meta(|m| m.projection = 4),
        "S4: projection 4 of table 7",
    );
    assert_rule(
        &b.reject_meta(|m| m.table = 8),
        "S4: projection 3 of table 8",
    );
}

#[test]
fn s5_columns_and_schema_columns() {
    let mut b = Bench::new();
    assert_rule(&b.reject_meta(|m| m.columns[0].0 = 2), "S5: columns");
    // Int64 → Float64 (a tag that changes no parse).
    assert_rule(&b.reject_meta(|m| m.columns[0].1 = 1), "S5: columns");
    // The columns in another order (the Text column stays in the middle, so the parse holds).
    assert_rule(&b.reject_meta(|m| m.columns.swap(0, 2)), "S5: columns");
    assert_rule(
        &b.reject_meta(|m| m.schema_columns = 13),
        "S5: schema_columns 13 above the table's 12",
    );
    // Equal or fewer slots are fine (the table may have grown since).
    let mut meta = b.meta.clone();
    meta.schema_columns = 5;
    let r = put(&b.vfs, 3, &file_bytes(3, &b.blocks, &meta.encode()));
    assert_eq!(load(&b.vfs, &r, &b.h, 1).unwrap().header.schema_columns, 5);
}

#[test]
fn s6_written_at_and_block_rows() {
    let mut b = Bench::new();
    assert_rule(
        &b.reject_meta(|m| m.written_at = 2),
        "S6: written_at 2 after replay_from 1",
    );
    assert_rule(&b.reject_meta(|m| m.block_rows = 0), "S6: block_rows 0");
    // Another block size than the engine's (review of item 2, L1: one encoding per segment):
    // in the file, and a valid file loaded by an engine configured otherwise.
    assert_rule(
        &b.reject_meta(|m| m.block_rows = 5),
        "S6: block_rows 5, the engine's is 4",
    );
    b.h.block_rows = 8;
    let meta = b.meta.clone();
    let blocks = b.blocks.clone();
    assert_rule(
        &b.reject(meta, blocks, false, &[]),
        "S6: block_rows 4, the engine's is 8",
    );
    b.h.block_rows = 4;
    // written_at < replay_from (a raised entry) loads.
    let mut meta = b.meta.clone();
    meta.written_at = 0;
    let r = put(&b.vfs, 3, &file_bytes(3, &b.blocks, &meta.encode()));
    assert_eq!(load(&b.vfs, &r, &b.h, 1).unwrap().header.written_at, ts(0));
}

#[test]
fn s7_block_index() {
    let mut b = Bench::new();
    assert_rule(
        &b.reject_meta(|m| m.blocks[1].offset += 1),
        "S7: block 1 at",
    );
    assert_rule(
        &b.reject_meta(|m| m.blocks[2].rows = 0),
        "S7: block 2 of 0 rows",
    );
    // Blocks of 4 rows in a file of block_rows 3 (the engine's, so S6 passes).
    b.h.block_rows = 3;
    assert_rule(
        &b.reject_meta(|m| m.block_rows = 3),
        "S7: block 0 of 4 rows, block_rows 3",
    );
    b.h.block_rows = 4;
    // A short block before the last.
    assert_rule(
        &b.reject_meta(|m| m.blocks[0].rows = 3),
        "S7: block 0 of 3 rows",
    );
    assert_rule(
        &b.reject_meta(|m| m.rows = 11),
        "S7: blocks hold 10 rows, meta says 11",
    );
    // The last block's length leaves a byte between the blocks and the meta region.
    assert_rule(
        &b.reject_meta(|m| m.blocks[2].len -= 1),
        "S7: blocks end at",
    );
    // A block index that misses the last block.
    assert_rule(
        &b.reject_meta(|m| m.blocks.truncate(2)),
        "S7: blocks end at",
    );
}

#[test]
fn s8_dictionaries() {
    let mut b = Bench::new();
    assert_rule(
        &b.reject_meta(|m| m.dicts[0].swap(0, 1)),
        "S8: column 1: entry 1 not ascending",
    );
    assert_rule(
        &b.reject_meta(|m| m.dicts[0][1] = m.dicts[0][0].clone()),
        "S8: column 1: entry 1 not ascending",
    );
    assert_rule(
        &b.reject_meta(|m| m.dicts[0][2] = Err(vec![0xFF, 0xFE].into())),
        "S8: column 1: entry 2 not UTF-8",
    );
}

#[test]
fn s9_block_crc_layout_and_width() {
    let mut b = Bench::new();
    // A block byte flipped with its CRC kept (the meta CRC is valid).
    let mut blocks = b.blocks.clone();
    blocks[1][3] ^= 0x10;
    let meta = b.meta.clone();
    assert_rule(
        &b.reject(meta, blocks, false, &[]),
        "S9: block 1: block CRC",
    );
    assert_rule(
        &b.reject_raw_block(0, |body| body.push(0)),
        "S9: block 0: not consumed exactly",
    );
    // Missing bytes: the last column's data cut short.
    assert_rule(
        &b.reject_raw_block(2, |body| {
            body.pop();
        }),
        "S9: block 2: column 2: unexpected end",
    );
    // Row-id width 65 (byte 8 of the block).
    assert_rule(
        &b.reject_raw_block(0, |body| body[8] = 65),
        "S9: block 0: row ids: width 65 above 64",
    );
    // An Int64 width above 64.
    assert_rule(
        &b.reject_block(0, |blk| {
            if let BlockData::Int64(_, p) = &mut blk.columns[0].data {
                p.width = 70;
                p.words = vec![0; (p.len * 70).div_ceil(64)];
            }
        }),
        "S9: block 0: column 0: width 70 above 64",
    );
    // A block shorter than its CRC.
    let mut blocks = b.blocks.clone();
    blocks[2] = vec![1, 2];
    let meta = b.meta.clone();
    assert_rule(
        &b.reject(meta, blocks, true, &[]),
        "S9: block 2: block shorter than its CRC",
    );
}

#[test]
fn s10_row_ids() {
    let mut b = Bench::new();
    // A repeated id within a block.
    assert_rule(
        &b.reject_block(0, |blk| blk.rows = Packed::pack(&[0, 2, 2, 6])),
        "S10: block 0: row id 2 not above",
    );
    // Descending within a block.
    assert_rule(
        &b.reject_block(0, |blk| blk.rows = Packed::pack(&[0, 4, 2, 6])),
        "S10: block 0: row id 2 not above",
    );
    // Not above the previous block's last id (6).
    assert_rule(
        &b.reject_block(1, |blk| blk.base = 6),
        "S10: block 1: row id 6 not above",
    );
    // At next_sequence: the last row is 18.
    assert_rule(
        &b.reject_meta(|m| m.next_sequence = 18),
        "S10: block 2: row id 18 at or above next_sequence 18",
    );
    // Overflow: block 2's offsets are 0 and 2, its base u64::MAX − 1, next_sequence u64::MAX.
    let mut blocks = b.blocks.clone();
    let mut blk = b.decoded[2].clone();
    blk.base = u64::MAX - 1;
    blocks[2] = block_bytes(&blk);
    let mut meta = b.meta.clone();
    meta.next_sequence = u64::MAX;
    assert_rule(
        &b.reject(meta, blocks, true, &[]),
        "S10: block 2: row id of row 1 overflows",
    );
    // A base that is not the block's first row id, the offsets compensating, so the row ids
    // are those of the valid file (review of item 2, H1: `Segment::position` searches the
    // bases; such a file loaded and `position(id 6)` was `None`). Block 1 holds 8, 10, 12, 14.
    assert_rule(
        &b.reject_block(1, |blk| {
            blk.base = 6;
            blk.rows = Packed::pack(&[2, 4, 6, 8]);
        }),
        "S10: block 1: base 6 is not the first row id (offset 2)",
    );
    // A later base below an earlier one (block 2 holds 16 and 18; block 1's base is 8): the
    // bases would not be sorted for the binary search.
    assert_rule(
        &b.reject_block(2, |blk| {
            blk.base = 0;
            blk.rows = Packed::pack(&[16, 18]);
        }),
        "S10: block 2: base 0 is not the first row id (offset 16)",
    );
}

/// `values` packed at `width` (at least the minimal one), as `Packed::pack` lays them out.
fn packed_at(values: &[u64], width: u32) -> Packed {
    let w = width as usize;
    let mut words = vec![0u64; (values.len() * w).div_ceil(64)];
    for (i, v) in values.iter().enumerate() {
        let (at, off) = (i * w / 64, i * w % 64);
        words[at] |= v << off;
        if off + w > 64 {
            words[at + 1] |= v >> (64 - off);
        }
    }
    Packed {
        width,
        len: values.len(),
        words,
    }
}

/// One-column, one-block files built by hand: `column` is the column's validity and data.
fn one_column(bench: &mut Bench, t: DataType, dict: &[&str], rows: u32, column: &[u8]) -> String {
    let mut body = Vec::new();
    body.extend_from_slice(&0u64.to_le_bytes());
    let ids: Vec<u64> = (0..u64::from(rows)).collect();
    put_packed(&mut body, &Packed::pack(&ids));
    body.extend_from_slice(column);
    let meta = Meta {
        written_at: 1,
        projection: 3,
        table: 7,
        next_sequence: 100,
        block_rows: 4,
        rows: u64::from(rows),
        schema_columns: 12,
        columns: vec![(1, p0_type_tag(t))],
        dicts: if t == DataType::Text {
            vec![dict.iter().map(|s| Ok(Arc::from(*s))).collect()]
        } else {
            vec![]
        },
        blocks: vec![BlockEntry {
            offset: 0,
            len: 0,
            rows,
            zones: vec![StoredZone {
                null_count: 0,
                values: None,
            }],
        }],
    };
    let h = bench.h.clone();
    bench.h = header(&[t], 4, 1, 100).expect();
    let why = bench.reject(meta, vec![with_crc(body)], true, &[]);
    bench.h = h;
    why
}

#[test]
fn s11_slot_values() {
    let mut b = Bench::new();
    // Text code not below dict_len: dict ["a"], code 1 (width 1).
    let text = [&[0x01][..], &[1], &1u64.to_le_bytes()].concat();
    assert_rule(
        &one_column(&mut b, DataType::Text, &["a"], 1, &text),
        "S11: block 0: column 0: Text code not below dict_len",
    );
    // Validity padding: one row, bit 1 set.
    let int = [&[0x03][..], &0i64.to_le_bytes(), &[0]].concat();
    assert_rule(
        &one_column(&mut b, DataType::Int64, &[], 1, &int),
        "S11: block 0: column 0: validity padding bits",
    );
    // Bool padding.
    let bool_ = [0x01, 0x03];
    assert_rule(
        &one_column(&mut b, DataType::Bool, &[], 1, &bool_),
        "S11: block 0: column 0: Bool padding bits",
    );
    // Packed padding: an Int64 of width 1 with bit 5 of its word set.
    let int = [
        &[0x01][..],
        &0i64.to_le_bytes(),
        &[1],
        &0x20u64.to_le_bytes(),
    ]
    .concat();
    assert_rule(
        &one_column(&mut b, DataType::Int64, &[], 1, &int),
        "S11: block 0: column 0: packed padding bits",
    );
    // Int64 above i64::MAX: base i64::MAX, offset 1.
    let int = [
        &[0x01][..],
        &i64::MAX.to_le_bytes(),
        &[1],
        &1u64.to_le_bytes(),
    ]
    .concat();
    assert_rule(
        &one_column(&mut b, DataType::Int64, &[], 1, &int),
        "S11: block 0: column 0: Int64 value above i64::MAX",
    );
    // A NULL slot that is not zero (Int64 offset 1, two rows, the second NULL).
    let int = [&[0x01][..], &0i64.to_le_bytes(), &[1], &2u64.to_le_bytes()].concat();
    assert_rule(
        &one_column(&mut b, DataType::Int64, &[], 2, &int),
        "S11: block 0: column 0: NULL slot not zero",
    );
    // Float64: a non-canonical NaN and a NULL slot holding 1.0.
    let float = [&[0x01][..], &0x7FF8_0000_0000_0001u64.to_le_bytes()].concat();
    assert_rule(
        &one_column(&mut b, DataType::Float64, &[], 1, &float),
        "S11: block 0: column 0: non-canonical float",
    );
    let float = [&[0x00][..], &1.0f64.to_bits().to_le_bytes()].concat();
    assert_rule(
        &one_column(&mut b, DataType::Float64, &[], 1, &float),
        "S11: block 0: column 0: NULL slot not zero",
    );
    // Bool NULL slot true.
    assert_rule(
        &one_column(&mut b, DataType::Bool, &[], 1, &[0x00, 0x01]),
        "S11: block 0: column 0: NULL slot not zero",
    );
    // Text NULL slot with code 1 (a valid code).
    let text = [&[0x01][..], &[1], &2u64.to_le_bytes()].concat();
    assert_rule(
        &one_column(&mut b, DataType::Text, &["a", "b"], 2, &text),
        "S11: block 0: column 0: NULL slot not zero",
    );
    // JSON: invalid, non-canonical, not UTF-8, and a NULL slot with a length.
    let json = |t: &[u8], valid: u8| [&[valid][..], &(t.len() as u32).to_le_bytes(), t].concat();
    assert_rule(
        &one_column(&mut b, DataType::Json, &[], 1, &json(b"{", 1)),
        "S11: block 0: column 0: invalid JSON",
    );
    assert_rule(
        &one_column(&mut b, DataType::Json, &[], 1, &json(b"[ 1]", 1)),
        "S11: block 0: column 0: non-canonical JSON",
    );
    assert_rule(
        &one_column(&mut b, DataType::Json, &[], 1, &json(&[0xFF], 1)),
        "S11: block 0: column 0: JSON not UTF-8",
    );
    assert_rule(
        &one_column(&mut b, DataType::Json, &[], 1, &json(b"1", 0)),
        "S11: block 0: column 0: NULL slot with a JSON length",
    );
    // A valid slot with length 0 is not JSON.
    assert_rule(
        &one_column(&mut b, DataType::Json, &[], 1, &json(b"", 1)),
        "S11: block 0: column 0: invalid JSON",
    );
    // Row-id padding bits (base fixture, block 2 holds two rows).
    assert_rule(
        &b.reject_block(2, |blk| {
            let used = blk.rows.len * blk.rows.width as usize;
            blk.rows.words[0] |= 1 << used;
        }),
        "S11: block 2: row id padding bits",
    );
    // In the base fixture: a valid Text code moved past the dictionary.
    assert_rule(
        &b.reject_block(0, |blk| {
            // The dictionary is a, b, c, d.
            let n = 4;
            blk.columns[1].data = BlockData::Text(Packed::pack(&[0, 1, n, 2]));
        }),
        "S11: block 0: column 1: Text code not below dict_len",
    );
}

/// The canonical-encoding rules of S11 (review of item 2, L1): a file is accepted only if it
/// is the writer's encoding of its segment.
#[test]
fn s11_canonical_encoding() {
    let mut b = Bench::new();
    // Block 0: row ids 0, 2, 4, 6 (width 3); Int64 -20, NULL, -10, -5 (base -20, offsets 0,
    // 0, 10, 15, width 4); Text codes 1, 0, 2, 0 (width 2) into a, b, c, d.
    assert_rule(
        &b.reject_block(0, |blk| blk.rows = packed_at(&[0, 2, 4, 6], 4)),
        "S11: block 0: row id width not minimal",
    );
    assert_rule(
        &b.reject_block(0, |blk| {
            blk.columns[0].data = BlockData::Int64(-20, packed_at(&[0, 0, 10, 15], 5));
        }),
        "S11: block 0: column 0: packed width not minimal",
    );
    // A base below the minimum, the offsets compensating (the values and zone map are the
    // valid file's).
    assert_rule(
        &b.reject_block(0, |blk| {
            blk.columns[0].data = BlockData::Int64(-21, Packed::pack(&[1, 0, 11, 16]));
        }),
        "S11: block 0: column 0: Int64 base not the block's minimum",
    );
    assert_rule(
        &b.reject_block(0, |blk| {
            blk.columns[1].data = BlockData::Text(packed_at(&[1, 0, 2, 0], 3))
        }),
        "S11: block 0: column 1: packed width not minimal",
    );
    // An all-NULL Int64 block with a nonzero base.
    let int = [&[0x00][..], &5i64.to_le_bytes(), &[0]].concat();
    assert_rule(
        &one_column(&mut b, DataType::Int64, &[], 1, &int),
        "S11: block 0: column 0: Int64 base not the block's minimum",
    );
    // A dictionary entry no row uses (appended, so the codes keep their values).
    assert_rule(
        &b.reject_meta(|m| m.dicts[0].push(Ok(Arc::from("e")))),
        "S11: column 1: dictionary entry 4 unused",
    );
}

/// The writer's `Text` and `Json` values streamed into the meta region equal the codec's
/// encoding (`put_value_to` hard-codes their tags).
#[test]
fn streamed_values_equal_the_codec() {
    for v in [
        Value::Null,
        Value::Bool(true),
        Value::Int64(-3),
        Value::Float64(nexdb_core::F64::new(1.5)),
        Value::text(""),
        Value::text("ab\u{e9}"),
        Value::Json(nexdb_core::Json::parse("{\"a\":[1,2]}").unwrap()),
    ] {
        let mut w = Writer::new();
        put_value(&mut w, &v);
        let mut out = Vec::new();
        put_value_to(&mut out, &v).unwrap();
        assert_eq!(out, w.into_bytes(), "{v:?}");
    }
}

/// A `SimVfs` that records the length of every append (the writer's buffer bound).
struct Recording {
    inner: SimVfs,
    appends: Arc<std::sync::Mutex<Vec<usize>>>,
}

struct RecordingFile {
    inner: Box<dyn VfsFile>,
    appends: Arc<std::sync::Mutex<Vec<usize>>>,
}

impl VfsFile for RecordingFile {
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
    fn read_all(&self) -> Result<Vec<u8>> {
        self.inner.read_all()
    }
    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.inner.read_at(offset, len)
    }
    fn append(&mut self, data: &[u8]) -> Result<()> {
        self.appends.lock().unwrap().push(data.len());
        self.inner.append(data)
    }
    fn sync(&mut self) -> Result<()> {
        self.inner.sync()
    }
    fn sync_data(&mut self) -> Result<()> {
        self.inner.sync_data()
    }
    fn sync_handle(&self) -> Result<Box<dyn nexdb_log::vfs::SyncHandle>> {
        self.inner.sync_handle()
    }
}

impl Vfs for Recording {
    fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        Ok(Box::new(RecordingFile {
            inner: self.inner.create(name)?,
            appends: self.appends.clone(),
        }))
    }
    fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
        self.inner.open(name)
    }
    fn open_read(&self, name: &str) -> Result<Box<dyn nexdb_log::vfs::VfsReadFile>> {
        self.inner.open_read(name)
    }
    fn list(&self) -> Result<Vec<String>> {
        self.inner.list()
    }
    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.inner.rename(from, to)
    }
    fn remove(&self, name: &str) -> Result<()> {
        self.inner.remove(name)
    }
    fn sync_dir(&self) -> Result<()> {
        self.inner.sync_dir()
    }
    fn random_u64(&self) -> u64 {
        self.inner.random_u64()
    }
}

/// Review of item 2, M1: the meta region is streamed through the 1 MiB buffer, not encoded
/// into a second copy and appended at once. A high-cardinality `Text` column (every value
/// distinct, a meta region of several MiB) reaches the file in appends of at most 1 MiB; a
/// `Json` value above 1 MiB (its block and its zone values) goes to the file in pieces of
/// its own size, never through a copy of the meta region. Both round-trip.
#[test]
fn meta_region_streams_through_the_buffer() {
    let n = 150_000u64;
    let rows: Vec<(RowId, Vec<Value>)> = (0..n)
        .map(|k| {
            let name = format!("tag-{:016x}", k.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            (id(k), vec![Value::Int64(k as i64), Value::text(&name)])
        })
        .collect();
    let types = [DataType::Int64, DataType::Text];
    let seg = Segment::build(ts(3), &types, BLOCK_ROWS, rows);
    let h = header(&types, BLOCK_ROWS as u32, 3, n);
    let vfs = Recording {
        inner: SimVfs::new(0),
        appends: Arc::default(),
    };
    let (r, stats) = write_segment_file(&vfs, FileId(3), &h, &root_of(seg.clone())).unwrap();
    assert_eq!(stats.dict_values, n);
    let appends = std::mem::take(&mut *vfs.appends.lock().unwrap());
    let bytes = vfs
        .inner
        .open(&file_name(r.id, FileKind::Segment))
        .unwrap()
        .read_all()
        .unwrap();
    let (footer, _) = Footer::decode(&bytes[bytes.len() - SEGMENT_FOOTER_LEN..]).unwrap();
    assert!(
        footer.meta_len > 3 * FLUSH_BYTES as u64,
        "meta {}",
        footer.meta_len
    );
    assert!(
        appends.iter().all(|a| *a <= FLUSH_BYTES),
        "an append above the buffer: {:?}",
        appends.iter().max()
    );
    let names = vfs.list().unwrap();
    let loaded = load_segment_file(&vfs, &names, &r, &h.expect(), ts(3)).unwrap();
    assert_eq!(loaded.segment, seg);

    // One row whose JSON value is 1.5 MiB: the block and both zone values are pieces of at
    // least 1 MiB, appended directly; nothing else is.
    let big = format!("\"{}\"", "x".repeat(3 << 19));
    let types = [DataType::Json];
    let rows = vec![(
        id(0),
        vec![Value::Json(nexdb_core::Json::parse(&big).unwrap())],
    )];
    let seg = Segment::build(ts(3), &types, BLOCK_ROWS, rows);
    let h = header(&types, BLOCK_ROWS as u32, 3, 1);
    let (r, _) = write_segment_file(&vfs, FileId(4), &h, &root_of(seg.clone())).unwrap();
    let appends = std::mem::take(&mut *vfs.appends.lock().unwrap());
    let large: Vec<usize> = appends
        .iter()
        .copied()
        .filter(|a| *a > FLUSH_BYTES)
        .collect();
    assert_eq!(large.len(), 3, "{appends:?}");
    assert!(large.iter().all(|a| *a < big.len() + 64), "{large:?}");
    let names = vfs.list().unwrap();
    assert_eq!(
        load_segment_file(&vfs, &names, &r, &h.expect(), ts(3))
            .unwrap()
            .segment,
        seg
    );
}

#[test]
fn s12_zone_maps() {
    let mut b = Bench::new();
    // A min that differs from the block's (the Int64 column of block 0: -20, -10).
    assert_rule(
        &b.reject_meta(|m| m.blocks[0].zones[0].values.as_mut().unwrap().0 = Value::Int64(-21)),
        "S12: block 0: column 0: zone map differs",
    );
    assert_rule(
        &b.reject_meta(|m| m.blocks[0].zones[0].null_count = 2),
        "S12: block 0: column 0: zone map differs",
    );
    // A Text max of another type.
    assert_rule(
        &b.reject_meta(|m| m.blocks[1].zones[1].values.as_mut().unwrap().1 = Value::Int64(0)),
        "S12: block 1: column 1: zone map differs",
    );
    // has_values 0 with fewer NULLs than rows.
    assert_rule(
        &b.reject_meta(|m| m.blocks[0].zones[1].values = None),
        "S12: block 0: column 1: has_values with 0 NULLs",
    );
    // has_values 1 with every row NULL.
    assert_rule(
        &b.reject_meta(|m| m.blocks[2].zones[2].null_count = 2),
        "S12: block 2: column 2: has_values with 2 NULLs",
    );
}

// ---------------------------------------------------------------------------------------------
// Fixtures (Phase 14 item 3's `FixtureBuilder::derived_files`)
// ---------------------------------------------------------------------------------------------

fn table(id: u32) -> TableDef {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: name != "k",
    };
    TableDef {
        id: TableId::new(id),
        name: format!("t{id}"),
        columns: vec![
            col("k", DataType::Int64),
            col("name", DataType::Text),
            col("score", DataType::Float64),
        ],
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
    }
}

fn catalog(ts: u64, version: u64, change: CatalogChange) -> Record {
    Record::Catalog(CatalogRecord {
        commit_ts: Timestamp::new(ts),
        catalog_version: CatalogVersion::new(version),
        change,
    })
}

fn commit(ts: u64, version: u64, mutations: Vec<RowMutation>) -> Record {
    Record::Commit(CommitRecord {
        commit_ts: Timestamp::new(ts),
        txn_id: TxnId::new(100 + ts),
        catalog_version: CatalogVersion::new(version),
        mutations,
    })
}

fn put_row(seq: u64, k: i64, name: Option<&str>, score: f64) -> RowMutation {
    RowMutation {
        table: TableId::new(0),
        row_id: RowId::new(seq),
        op: MutationOp::Put(Row::new(vec![
            Value::Int64(k),
            name.map_or(Value::Null, Value::text),
            Value::float(score),
        ])),
    }
}

/// A fixture whose projection `(name, k)` is persisted with a real segment file through
/// [`write_fixture_derived_file`] (the index keeps the placeholder); the plan names it, and it
/// loads as the projection of the model at `written_at`, raised or not.
#[test]
fn fixture_derived_files_are_real_segments() {
    let p0 = ProjectionId::new(0);
    let records = vec![
        catalog(1, 1, CatalogChange::CreateTable(table(0))),
        commit(
            2,
            1,
            vec![put_row(0, 10, Some("x"), 1.5), put_row(1, 11, None, 2.0)],
        ),
        catalog(
            3,
            2,
            CatalogChange::CreateProjection(ProjectionDef {
                id: p0,
                name: "p0".to_owned(),
                table: TableId::new(0),
                columns: vec![ColumnId::new(1), ColumnId::new(0)],
            }),
        ),
        catalog(
            4,
            3,
            CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(0),
                name: "i0".to_owned(),
                table: TableId::new(0),
                kind: nexdb_core::IndexKind::Bitmap {
                    columns: vec![nexdb_core::BitmapColumn::plain(ColumnId::new(0))],
                },
            }),
        ),
        commit(
            5,
            3,
            vec![
                put_row(1, 11, Some("b"), 2.0),
                put_row(2, 12, Some("a"), 0.5),
            ],
        ),
        commit(
            6,
            3,
            vec![RowMutation {
                table: TableId::new(0),
                row_id: RowId::new(0),
                op: MutationOp::Delete,
            }],
        ),
        commit(7, 3, vec![put_row(3, 13, Some("x"), 9.0)]),
    ];
    for (written_at, replay_from) in [(6, 6), (5, 5), (7, 7)] {
        let vfs = SimVfs::new(0);
        let builder = FixtureBuilder::new(records.clone())
            .system_at(7)
            .derived_carried(RepKey::Projection(p0), written_at, replay_from)
            .derived_at(RepKey::Index(IndexId::new(0)), 7)
            .derived_files(Arc::new(write_fixture_derived_file));
        let manifest = builder.write(&vfs).unwrap();
        let DerivedState::Persisted(entry) = manifest.derived[&RepKey::Projection(p0)] else {
            panic!("persisted");
        };
        let model = model_at(&records, ts(written_at)).unwrap();
        let (def, _) = &model.projections[&p0];
        let t = &model.tables[&TableId::new(0)];
        let expect = SegmentFileExpect::for_projection(def, &t.def, BLOCK_ROWS);
        let loaded = load_segment_file(
            &vfs,
            &vfs.list().unwrap(),
            &entry.file,
            &expect,
            entry.replay_from,
        )
        .unwrap();
        let rows: Vec<(RowId, Vec<Value>)> = t
            .rows
            .iter()
            .map(|(id, (_, row))| (*id, vec![row.values()[1].clone(), row.values()[0].clone()]))
            .collect();
        assert_eq!(rows_of(&loaded.segment), rows);
        assert_eq!(loaded.header.written_at, ts(written_at));
        assert_eq!(loaded.header.next_sequence, t.next_sequence);
        assert_eq!(loaded.segment.t0(), entry.replay_from);
    }
}

// ---------------------------------------------------------------------------------------------
// Measurement (Phase 14 item 2 table; ignored, run in release by hand)
// ---------------------------------------------------------------------------------------------

/// Write and load times of the item 2 measurement shapes (release, `SimVfs`, 1 024-row blocks):
/// `cargo test -p nexdb-column --release --lib file::tests::measure_write_and_load -- --ignored
/// --nocapture`. The 4× run's `(k, ver)` (1.2 M rows, row ids with gaps, `k` in sequence order,
/// `ver` below 8) and the L1-like `(id, category /1 000 values/, value < 10^6)` (1 M dense rows).
#[test]
#[ignore = "measurement; run in release by hand"]
#[allow(clippy::disallowed_methods)] // measurement code (wall-clock timing)
fn measure_write_and_load() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let shapes: [(&str, Vec<DataType>, usize); 2] = [
        (
            "4x (k, ver)",
            vec![DataType::Int64, DataType::Int64],
            1_200_000,
        ),
        (
            "L1 (id, category, value)",
            vec![DataType::Int64, DataType::Text, DataType::Int64],
            1_000_000,
        ),
    ];
    let categories: Vec<Value> = (0..1_000)
        .map(|c| Value::text(&format!("category-{c:04}")))
        .collect();
    for (name, types, n) in shapes {
        let mut seq = 0u64;
        let rows: Vec<(RowId, Vec<Value>)> = (0..n)
            .map(|i| {
                let values = if types.len() == 2 {
                    seq += 1 + next() % 2;
                    vec![Value::Int64(seq as i64), Value::Int64((next() % 8) as i64)]
                } else {
                    seq = i as u64;
                    vec![
                        Value::Int64(i as i64),
                        categories[(next() % 1_000) as usize].clone(),
                        Value::Int64((next() % 1_000_000) as i64),
                    ]
                };
                (id(seq), values)
            })
            .collect();
        let seg = Segment::build(ts(9), &types, BLOCK_ROWS, rows);
        let root = root_of(seg.clone());
        let h = header(&types, BLOCK_ROWS as u32, 9, seq + 1);
        let vfs = SimVfs::new(0);
        let (mut w, mut l) = (Vec::new(), Vec::new());
        let mut r = None;
        for k in 0..9u64 {
            let t = std::time::Instant::now();
            let (fr, _) = write(&vfs, 10 + k, &h, &root);
            w.push(t.elapsed());
            let t = std::time::Instant::now();
            let loaded = load(&vfs, &fr, &h.expect(), 9).unwrap();
            l.push(t.elapsed());
            assert_eq!(loaded.segment, seg);
            r = Some((fr, loaded.segment.heap_bytes()));
        }
        let (fr, heap) = r.unwrap();
        w.sort();
        l.sort();
        println!(
            "{name}: {n} rows, file {} B ({:.2} B/row), heap {:.1} MiB, write min {:?} median {:?}, load min {:?} median {:?} (9 runs)",
            fr.len,
            fr.len as f64 / n as f64,
            heap as f64 / f64::from(1 << 20),
            w[0],
            w[4],
            l[0],
            l[4]
        );
    }
}
