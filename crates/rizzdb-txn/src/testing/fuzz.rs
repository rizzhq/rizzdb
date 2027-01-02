//! Deterministic decoder fuzzing entrypoints and baseline seed-corpus builders for on-disk
//! storage, sidecar index, WAL, and manifest formats (ADR-0014, docs/internals/storage-and-wal.md, ADR-0036,
//! docs/internals/indexes-and-segments.md, docs/internals/storage-and-wal.md).
//!
//! Shared between fast deterministic corpus replay in crate `tests/fast` binaries, time-bounded
//! `nightly.yml` fuzz smoke (`scripts/fuzz-smoke.py`), and `fuzz/fuzz_targets/*.rs` (`cargo-fuzz`).
//! Every entrypoint exercises **both** raw input bytes (testing magic/length/CRC gates) **and**
//! CRC32C-recomputed copies of the input so byte-level mutations reach deep structural decoders
//! instead of stopping at outer checksums.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::schema::{BitmapColumn, ColumnDef, TableDefInput, TableStorage};
use rizzdb_core::{
    Bands, Column, ColumnId, DataType, F64, IndexDef, IndexId, IndexKind, Json, PhysicalType, Row,
    TableDef, TableId, TextFilter, Timestamp, Value, ValueRange,
};
use rizzdb_index::fts::FtsInsertScratch;
use rizzdb_index::pbitmap::Candidates;
use rizzdb_index::segment::bitmap::{
    BitmapSegmentExpect, BitmapSegmentReader, FOOTER_LEN as SEG_FOOTER_LEN, PositionHeader,
};
use rizzdb_index::segment::delta::{BitmapDelta, BitmapRowChange};
use rizzdb_index::segment::eval::BitmapSnapshot;
use rizzdb_index::segment::fulltext::{
    FtsDelta, FtsRowChange, FtsSegmentExpect, FtsSegmentReader, FtsSnapshot,
    flush_fts_delta_to_segment, prepare_fts_doc,
};
use rizzdb_index::segment::json_bitmap::{
    JsonBitmapDelta, JsonBitmapSegmentReader, JsonBitmapSnapshot, JsonRowChange, JsonSegmentExpect,
    PreparedJsonKeySet, flush_json_delta_to_segment,
};
use rizzdb_index::segment::merge::flush_delta_to_segment;
use rizzdb_log::codec::{Reader, decode_record, encode_record};
use rizzdb_log::files::{FileId, FileKind, FileRef, file_name};
use rizzdb_log::manifest::{
    DerivedEntry, DerivedState, EDIT_HEADER_LEN, EditOp, IndexSegmentFamily, IndexSegmentRef,
    LsmEntry, LsmTree, MANIFEST_V10_MAGIC, ManifestDecode, ManifestEdit, ManifestV2, RepKey,
    RunRef, SystemEntry, TableComponent,
};
use rizzdb_log::wal::{
    HEADER_LEN as WAL_HEADER_LEN, SEGMENT_FORMAT, SEGMENT_MAGIC, SegmentHeader, frames_end,
    read_wal, segment_name,
};
use rizzdb_log::{
    CatalogChange, CatalogRecord, CommitRecord, DurableMeta, MutationOp, Record, RowMutation,
    SimVfs, Vfs, crc32c, crc32c_append,
};
use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
use rizzdb_lsm::encoding::{Encoding, FusedCheck, PackedU64, ValueChunk, encode_slot};
use rizzdb_lsm::fsst::FsstTable;
use rizzdb_lsm::group::{CheckedGroup, ChunkId, decode_directory};
use rizzdb_lsm::lz4::decompress_block;
use rizzdb_lsm::run::run_header_crc;
use rizzdb_lsm::{Block, BloomFilter, RunCursor, RunHandle, RunProps, Seek, Tree, key_hash};

use crate::{Engine, EngineConfig, Maintenance, RowStorage};

/// Cap on single decoder fuzz input size (`256 KiB`) so per-input execution remains bounded.
const MAX_FUZZ_DECODER_BYTES: usize = 256 * 1024;

/// 2-byte prefix marking a standalone `ValueChunk` corpus seed:
/// `[b'V', b'C', spec_code, puts_lo, puts_hi, chunk_bytes...]`.
pub const VALUE_CHUNK_SEED_MAGIC: [u8; 2] = *b"VC";

fn write_sim_file(vfs: &SimVfs, name: &str, bytes: &[u8]) -> Result<(), rizzdb_core::Error> {
    let mut f = vfs.create(name)?;
    f.append(bytes)?;
    f.sync()?;
    vfs.sync_dir()
}

fn patch_trailing_crc32c(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 4 {
        return None;
    }
    let mut out = bytes.to_vec();
    let body_len = out.len() - 4;
    let crc = crc32c(&out[..body_len]);
    out[body_len..].copy_from_slice(&crc.to_le_bytes());
    Some(out)
}

fn unbounded_range() -> ValueRange {
    ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Unbounded,
        upper: Bound::Unbounded,
    }
}

fn inclusive_range(lo: Value, hi: Value) -> ValueRange {
    ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(lo),
        upper: Bound::Included(hi),
    }
}

fn spec_from_code(code: u8) -> ColumnSpec {
    let nullable = (code & 0x80) != 0;
    let data_type = match code & 0x07 {
        0 => DataType::Int64,
        1 => DataType::Float64,
        2 => DataType::Bool,
        3 => DataType::Text,
        4 => DataType::Json,
        5 => DataType::Bytes,
        6 => DataType::decimal(10, 2).expect("valid decimal"),
        _ => DataType::from_sql_name("TIMESTAMP").expect("TIMESTAMP"),
    };
    ColumnSpec {
        data_type,
        nullable,
    }
}

fn code_from_spec(spec: ColumnSpec) -> u8 {
    let dec10_2 = DataType::decimal(10, 2).expect("valid decimal");
    let base = if spec.data_type == DataType::Int64 {
        0
    } else if spec.data_type == DataType::Float64 {
        1
    } else if spec.data_type == DataType::Bool {
        2
    } else if spec.data_type == DataType::Text {
        3
    } else if spec.data_type == DataType::Json {
        4
    } else if spec.data_type == DataType::Bytes {
        5
    } else if spec.data_type == dec10_2 {
        6
    } else {
        7
    };
    if spec.nullable { base | 0x80 } else { base }
}

fn fuzz_column_specs() -> Arc<[ColumnSpec]> {
    Arc::from([
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: false,
        },
        ColumnSpec {
            data_type: DataType::Text,
            nullable: true,
        },
        ColumnSpec {
            data_type: DataType::Float64,
            nullable: true,
        },
        ColumnSpec {
            data_type: DataType::Json,
            nullable: true,
        },
        ColumnSpec {
            data_type: DataType::Bool,
            nullable: false,
        },
    ])
}

/// Decodes a `VC`-prefixed `ValueChunk` seed and exercises full column materialization, returning
/// its [`Encoding`] so tests can verify that all 11 encodings remain live in the corpus.
pub fn decode_tagged_value_chunk_seed(data: &[u8]) -> std::result::Result<Encoding, String> {
    if !data.starts_with(&VALUE_CHUNK_SEED_MAGIC) || data.len() < 5 {
        return Err("missing VC seed header".to_owned());
    }
    let spec = spec_from_code(data[2]);
    let puts = u16::from_le_bytes([data[3], data[4]]) as u32;
    let raw: Arc<[u8]> = Arc::from(&data[5..]);
    let full = ValueChunk::full(Arc::clone(&raw), spec, puts).map_err(|e| e.to_string())?;
    let col = full.decode_all_column().map_err(|e| e.to_string())?;
    if col.len() != puts as usize {
        return Err(format!("decoded {} rows, expected {puts}", col.len()));
    }
    exercise_decoded_value_chunk(&full);
    let structural = ValueChunk::structural(raw, spec, puts).map_err(|e| e.to_string())?;
    exercise_decoded_value_chunk(&structural);
    Ok(full.encoding())
}

fn exercise_decoded_value_chunk(chunk: &ValueChunk) {
    let len = chunk.len();
    let _ = chunk.decode_all_column();
    if len > 0 {
        let _ = chunk.get(0);
        let _ = chunk.get(len / 2);
        let _ = chunk.get(len - 1);

        let dt = chunk.spec().data_type;
        let mut out = Column::with_capacity(dt, len);
        let mut check = FusedCheck::new(chunk);
        if chunk
            .decode_range(0..len, &mut out, Some(&mut check))
            .is_ok()
        {
            let _ = check.finish(chunk, None);
        }

        let sel: [u32; 3] = [0, (len / 2) as u32, (len - 1) as u32];
        let mut gathered = Column::with_capacity(dt, 3);
        let _ = chunk.gather(&sel, &mut gathered);

        let range = match dt.physical() {
            PhysicalType::I64 => {
                if chunk.selects_i64() && dt == DataType::Int64 {
                    let mut i64_keep = Vec::new();
                    let mut i64_out = Column::with_capacity(dt, len);
                    let mut c2 = FusedCheck::new(chunk);
                    let _ = chunk.select_i64(
                        0..len,
                        (-100, 10_000),
                        Some(&mut c2),
                        &mut i64_keep,
                        &mut i64_out,
                    );
                }
                if dt == DataType::Int64 {
                    inclusive_range(Value::Int64(0), Value::Int64(1_000))
                } else {
                    unbounded_range()
                }
            }
            PhysicalType::F64 => inclusive_range(Value::float(-10.0), Value::float(1_000.0)),
            PhysicalType::Bool => inclusive_range(Value::Bool(true), Value::Bool(true)),
            PhysicalType::Text => {
                let tf = TextFilter::like(ColumnId::ZERO, "%a%", false);
                let mut tk = Vec::new();
                let mut tout = Column::with_capacity(DataType::Text, len);
                let mut c2 = FusedCheck::new(chunk);
                let _ =
                    chunk.select_text(0..len, &tf, None, Some(&mut c2), &mut tk, Some(&mut tout));
                let _ = chunk.text_dict();
                inclusive_range(Value::text("a"), Value::text("z"))
            }
            _ => unbounded_range(),
        };
        let mut sel_u32 = Vec::new();
        let mut c3 = FusedCheck::new(chunk);
        let _ = chunk.select(&range, 0..len, &mut sel_u32, Some(&mut c3));

        if let Some((subcols, _)) = chunk.shredded_parts() {
            let all = unbounded_range();
            for sc in subcols.iter().take(4) {
                let mut sub_out = Column::with_capacity(sc.data_type, len);
                let _ = chunk.decode_json_subcolumn(sc.path, sc.data_type, 0..len, &mut sub_out);
                let mut sub_keep = Vec::new();
                let _ = chunk.select_json_subcolumn(
                    sc.path,
                    sc.data_type,
                    &all,
                    0..len,
                    &mut sub_keep,
                    None,
                );
            }
        }
    }
}

fn exercise_value_chunk_bytes(bytes: &[u8], spec: ColumnSpec, puts: u32) {
    let raw: Arc<[u8]> = Arc::from(bytes);
    if let Ok(c) = ValueChunk::structural(Arc::clone(&raw), spec, puts) {
        exercise_decoded_value_chunk(&c);
    }
    let _ = ValueChunk::full(raw, spec, puts);

    if let Some(patched) = patch_trailing_crc32c(bytes) {
        let arc: Arc<[u8]> = Arc::from(patched);
        if let Ok(c) = ValueChunk::structural(Arc::clone(&arc), spec, puts) {
            exercise_decoded_value_chunk(&c);
        }
        let _ = ValueChunk::full(arc, spec, puts);
    }
}

/// Extracts `(last_seq_or_zero, offset, len)` entries from an LSM `.run` index block slice when
/// structurally within bounds.
fn parse_run_index_entries(idx_slice: &[u8]) -> Vec<(u64, usize, usize)> {
    let mut out = Vec::new();
    if idx_slice.len() < 4 {
        return out;
    }
    let count = u32::from_le_bytes(idx_slice[0..4].try_into().expect("4")) as usize;
    let table_end = 4usize.saturating_add(count.saturating_mul(4));
    if count > 4096 || table_end > idx_slice.len() {
        return out;
    }
    for i in 0..count {
        let entry_rel =
            u32::from_le_bytes(idx_slice[4 + i * 4..8 + i * 4].try_into().expect("4")) as usize;
        let Some(rest) = idx_slice.get(entry_rel..) else {
            break;
        };
        if rest.len() < 4 {
            break;
        }
        let klen = u32::from_le_bytes(rest[0..4].try_into().expect("4")) as usize;
        let Some(key_bytes) = rest.get(4..4usize.saturating_add(klen)) else {
            break;
        };
        let last_seq = if key_bytes.len() == 8 {
            u64::from_be_bytes(key_bytes.try_into().expect("8"))
        } else {
            i as u64
        };
        let meta_pos = 4 + klen;
        let Some(tail) = rest.get(meta_pos..meta_pos.saturating_add(20)) else {
            break;
        };
        let boff = u64::from_le_bytes(tail[8..16].try_into().expect("8"));
        let blen = u32::from_le_bytes(tail[16..20].try_into().expect("4"));
        let (Ok(bo), Ok(bl)) = (usize::try_from(boff), usize::try_from(blen)) else {
            break;
        };
        out.push((last_seq, bo, bl));
    }
    out
}

fn patch_lsm_run_bytes(data: &[u8], specs: &[ColumnSpec]) -> Option<Vec<u8>> {
    const RUN_HEADER_LEN: usize = 32;
    const RUN_FOOTER_LEN: usize = 64;
    if data.len() < RUN_HEADER_LEN + RUN_FOOTER_LEN {
        return None;
    }
    let mut out = data.to_vec();
    out[0..8].copy_from_slice(&FileKind::Run.magic());
    out[8..16].copy_from_slice(&1u64.to_le_bytes());
    out[18..20].copy_from_slice(&[0, 0]);
    let hcrc = run_header_crc(&out[..28]);
    out[28..32].copy_from_slice(&hcrc);

    let footer_at = out.len() - RUN_FOOTER_LEN;
    let index_off =
        u64::from_le_bytes(out[footer_at..footer_at + 8].try_into().expect("8")) as usize;
    let index_len =
        u32::from_le_bytes(out[footer_at + 8..footer_at + 12].try_into().expect("4")) as usize;
    let filter_len =
        u32::from_le_bytes(out[footer_at + 20..footer_at + 24].try_into().expect("4")) as usize;
    let zones_len =
        u32::from_le_bytes(out[footer_at + 24..footer_at + 28].try_into().expect("4")) as usize;
    let props_len =
        u32::from_le_bytes(out[footer_at + 36..footer_at + 40].try_into().expect("4")) as usize;

    if index_off >= RUN_HEADER_LEN
        && index_off
            .checked_add(index_len)
            .and_then(|x| x.checked_add(filter_len))
            .and_then(|x| x.checked_add(props_len))
            .and_then(|x| x.checked_add(zones_len))
            == Some(footer_at)
    {
        let idx_entries = parse_run_index_entries(&out[index_off..index_off + index_len]);
        if zones_len == 0 {
            for (_, bo, bl) in idx_entries {
                if bl >= 8
                    && bo >= RUN_HEADER_LEN
                    && bo.checked_add(bl).is_some_and(|end| end <= index_off)
                {
                    let crc = crc32c(&out[bo..bo + bl - 4]);
                    out[bo + bl - 4..bo + bl].copy_from_slice(&crc.to_le_bytes());
                }
            }
        } else {
            let props_off = index_off + index_len + filter_len;
            let dir_start = footer_at - zones_len;
            if let Ok(props) = RunProps::decode(&out[props_off..props_off + props_len]) {
                let last_seqs: Vec<u64> = idx_entries.iter().map(|e| e.0).collect();
                let group_lens: Vec<u32> = idx_entries.iter().map(|e| e.2 as u32).collect();
                if let Ok(groups) = decode_directory(
                    &out[dir_start..footer_at],
                    specs,
                    &last_seqs,
                    &group_lens,
                    props.entries,
                    props.distinct_keys,
                ) {
                    for (g_idx, g) in groups.iter().enumerate() {
                        let base = idx_entries[g_idx].1;
                        let fixed = [ChunkId::Sequences, ChunkId::Timestamps, ChunkId::Kinds];
                        let slots = (0..g.slots).map(ChunkId::Slot);
                        for cid in fixed.into_iter().chain(slots) {
                            let r = g.chunk_range(cid);
                            if r.end > r.start
                                && r.end - r.start >= 4
                                && base.checked_add(r.end).is_some_and(|e| e <= index_off)
                            {
                                let s = base + r.start;
                                let e = base + r.end;
                                let crc = crc32c(&out[s..e - 4]);
                                out[e - 4..e].copy_from_slice(&crc.to_le_bytes());
                            }
                        }
                    }
                }
            }
        }
        let meta_crc = crc32c(&out[index_off..footer_at]);
        out[footer_at + 40..footer_at + 44].copy_from_slice(&meta_crc.to_le_bytes());
    }

    out[footer_at + 48..footer_at + 56].copy_from_slice(&1u64.to_le_bytes());
    out[footer_at + 56..footer_at + 60].copy_from_slice(b"RZRF");
    let fcrc = crc32c(&out[footer_at..footer_at + 60]);
    out[footer_at + 60..footer_at + 64].copy_from_slice(&fcrc.to_le_bytes());
    Some(out)
}

fn try_open_and_scan_run(bytes: &[u8], specs: &Arc<[ColumnSpec]>) {
    if bytes.len() < 96 {
        return;
    }
    let footer_crc = u32::from_le_bytes(
        bytes[bytes.len() - 4..]
            .try_into()
            .expect("4-byte footer crc"),
    );
    let table_id = TableId::new(u32::from_le_bytes(
        bytes[20..24].try_into().unwrap_or([1, 0, 0, 0]),
    ));
    let idx_id = u32::from_le_bytes(bytes[24..28].try_into().unwrap_or([1, 0, 0, 0]));
    let tree = match bytes[16] {
        2 | 3 => Tree::Index(IndexId::new(idx_id.max(1))),
        _ => Tree::Rows,
    };
    let format = if bytes[17] == 2 && matches!(tree, Tree::Rows) {
        BlockFormat::Columns(Arc::clone(specs))
    } else {
        BlockFormat::Entries
    };
    let vfs = SimVfs::new(1);
    let name = file_name(FileId(1), FileKind::Run);
    if write_sim_file(&vfs, &name, bytes).is_err() {
        return;
    }
    let run_ref = RunRef {
        file: FileRef {
            id: FileId(1),
            len: bytes.len() as u64,
            footer_crc,
        },
        entries: 1,
        data_bytes: 0,
        min_ts: Timestamp::new(1),
        max_ts: Timestamp::new(100),
        min_key: Box::from([0u8; 0]),
        max_key: Box::from([0xFFu8; 8]),
    };
    if let Ok(handle) = RunHandle::open_format(&vfs, &run_ref, tree, table_id, &format) {
        let handle = Arc::new(handle);
        let probe_key = [0u8, 0, 0, 0, 0, 0, 0, 1];
        let _ = handle.may_contain(&probe_key, key_hash(&probe_key));
        let _ = handle.get(&probe_key, key_hash(&probe_key), Timestamp::new(50));
        match handle.format() {
            BlockFormat::Entries => {
                for i in 0..handle.block_count().min(32) {
                    if let Ok(blk) = handle.read_block(i) {
                        for j in 0..blk.len().min(16) {
                            let _ = blk.build_row(j);
                        }
                    }
                }
                if let Ok(mut cur) = RunCursor::seek(Arc::clone(&handle), Seek::First) {
                    for _ in 0..64 {
                        if cur.entry().is_none() || cur.advance().is_err() {
                            break;
                        }
                    }
                }
            }
            BlockFormat::Columns(col_specs) => {
                if let Ok(groups) = handle.groups() {
                    for g in 0..groups.len().min(16) {
                        if let Ok(raw) = handle.read_raw(g) {
                            let _ =
                                CheckedGroup::check(Arc::clone(raw.bytes()), col_specs, &groups[g]);
                        }
                        let _ = handle.chunk(g, ChunkId::Sequences);
                        let _ = handle.chunk(g, ChunkId::Timestamps);
                        let _ = handle.chunk(g, ChunkId::Kinds);
                        for s in 0..groups[g].slots {
                            let _ = handle.chunk(g, ChunkId::Slot(s));
                        }
                    }
                }
            }
        }
    }
}

/// Fuzzes LSM `.run` files, all 11 `ValueChunk` column encodings (`For`, `Float`, `Bool`, `Dict`,
/// `Plain`, `Rle`, `Fsst`, `DictFsst`, `JsonShredded`, `Delta2`, `FloatXor`), `LZ4` block
/// decompression, `FsstTable`, `PackedU64`, `BloomFilter`, `RunProps`, `Block` (formats 0/3/4),
/// and `decode_directory` over both raw and CRC32C-recomputed inputs.
pub fn fuzz_lsm_run_bytes(data: &[u8]) {
    if data.is_empty() || data.len() > MAX_FUZZ_DECODER_BYTES {
        return;
    }

    // 1. Tagged `VC` ValueChunk seed path.
    if data.starts_with(&VALUE_CHUNK_SEED_MAGIC) && data.len() >= 5 {
        let spec = spec_from_code(data[2]);
        let puts = (u16::from_le_bytes([data[3], data[4]]) as u32).min(1024);
        exercise_value_chunk_bytes(&data[5..], spec, puts);
    }

    // 2. Arbitrary ValueChunk + PackedU64 + LZ4 + FSST + Bloom + RunProps + Block fuzzing.
    if data.len() >= 4 {
        let spec = spec_from_code(data[0]);
        let puts = u32::from(data[1]);
        exercise_value_chunk_bytes(&data[2..], spec, puts);

        let n_u64 = usize::from(data[1]).min(256);
        let raw_arc: Arc<[u8]> = Arc::from(&data[2..]);
        if let Ok(p) = PackedU64::structural(Arc::clone(&raw_arc), n_u64) {
            let _ = p.to_vec();
            if n_u64 > 0 {
                let _ = p.gallop(0, 42);
            }
        }
        let _ = PackedU64::full(raw_arc, n_u64);
        if let Some(patched) = patch_trailing_crc32c(&data[2..]) {
            let p_arc: Arc<[u8]> = Arc::from(patched);
            if let Ok(p) = PackedU64::structural(Arc::clone(&p_arc), n_u64) {
                let _ = p.to_vec();
                if n_u64 > 0 {
                    let _ = p.gallop(0, 42);
                }
            }
            let _ = PackedU64::full(p_arc, n_u64);
        }

        let out_cap = (usize::from(u16::from_le_bytes([data[0], data[1]]))) & 0x3FFF;
        let mut lz4_out = Vec::new();
        let _ = decompress_block(&data[2..], out_cap, &mut lz4_out);

        let mut at = 0usize;
        if let Ok(tbl) = FsstTable::parse(data, &mut at, "fuzz") {
            let mut decomp = Vec::new();
            let _ = tbl.decompress_into(&data[at..], &mut decomp);
        }
    }

    let _ = BloomFilter::decode(data);
    let _ = RunProps::decode(data);

    let tree = match data[0] % 2 {
        1 => Tree::Index(IndexId::new(1)),
        _ => Tree::Rows,
    };
    let _ = Block::decode(data, tree);
    let _ = Block::decode_v3_owned(data.to_vec(), tree);
    if tree.is_key_form() {
        let _ = Block::decode_v4_owned(data.to_vec(), tree);
    }
    if let Some(patched_blk) = patch_trailing_crc32c(data) {
        if let Ok(b) = Block::decode(&patched_blk, tree) {
            for i in 0..b.len().min(16) {
                let _ = b.build_row(i);
            }
        }
        if let Ok(b) = Block::decode_v3_owned(patched_blk.clone(), tree) {
            for i in 0..b.len().min(16) {
                let _ = b.build_row(i);
            }
        }
        if tree.is_key_form()
            && let Ok(b) = Block::decode_v4_owned(patched_blk, tree)
        {
            for i in 0..b.len().min(16) {
                let _ = b.build_row(i);
            }
        }
    }

    let specs = fuzz_column_specs();
    let _ = decode_directory(data, &specs, &[8], &[1024], 8, 8);

    // 3. Full `.run` open + scan (raw and CRC-patched).
    try_open_and_scan_run(data, &specs);
    if let Some(patched_run) = patch_lsm_run_bytes(data, &specs) {
        try_open_and_scan_run(&patched_run, &specs);
    }
}

fn patch_seg_envelope_crcs(
    data: &[u8],
    family: rizzdb_log::manifest::IndexSegmentFamily,
) -> Option<Vec<u8>> {
    let magic = FileKind::IndexSegment.magic();
    if data.len() < magic.len() + SEG_FOOTER_LEN {
        return None;
    }
    let mut out = data.to_vec();
    out[..magic.len()].copy_from_slice(&magic);

    let f_off = out.len() - SEG_FOOTER_LEN;
    let meta_off = u64::from_le_bytes(out[f_off..f_off + 8].try_into().expect("8")) as usize;
    let meta_len = u32::from_le_bytes(out[f_off + 8..f_off + 12].try_into().expect("4")) as usize;
    if meta_off >= magic.len() && meta_off.checked_add(meta_len) == Some(f_off) {
        let meta_crc = crc32c(&out[meta_off..f_off]);
        out[f_off + 12..f_off + 16].copy_from_slice(&meta_crc.to_le_bytes());
    }
    out[f_off + 36] = family.tag();
    out[f_off + 37] &= 1;
    out[f_off + 38] = 0;
    out[f_off + 39] = 0;
    out[f_off + 40..f_off + 44].copy_from_slice(b"RZSF");
    let fcrc = crc32c(&out[f_off..f_off + 44]);
    out[f_off + 44..f_off + 48].copy_from_slice(&fcrc.to_le_bytes());
    Some(out)
}

fn seg_ref_from_footer(bytes: &[u8], is_base: bool, min_ts: Timestamp) -> Option<IndexSegmentRef> {
    if bytes.len() < FileKind::IndexSegment.magic().len() + SEG_FOOTER_LEN {
        return None;
    }
    let f_off = bytes.len() - SEG_FOOTER_LEN;
    let row_count = u64::from_le_bytes(bytes[f_off + 16..f_off + 24].try_into().expect("8"));
    let max_ts = Timestamp::new(u64::from_le_bytes(
        bytes[f_off + 24..f_off + 32].try_into().expect("8"),
    ));
    let footer_crc = u32::from_le_bytes(bytes[f_off + 44..f_off + 48].try_into().expect("4"));
    Some(IndexSegmentRef {
        file: FileRef {
            id: FileId(1),
            len: bytes.len() as u64,
            footer_crc,
        },
        is_base,
        min_ts,
        max_ts,
        row_count,
    })
}

fn patch_trailing_crc_range(buf: &mut [u8], off: u64, len: u32) {
    let Ok(start) = usize::try_from(off) else {
        return;
    };
    let len = len as usize;
    if len < 5 {
        return;
    }
    let Some(end) = start.checked_add(len) else {
        return;
    };
    if end > buf.len() {
        return;
    }
    let body_end = end - 4;
    let crc = crc32c(&buf[start..body_end]);
    buf[body_end..end].copy_from_slice(&crc.to_le_bytes());
}

fn patch_fts_inner_block_crcs(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut patched = patch_seg_envelope_crcs(bytes, IndexSegmentFamily::Fulltext)?;
    let mem = rizzdb_core::MemoryManager::unlimited();
    let cols = vec![ColumnId::new(1), ColumnId::new(2)];
    let vfs = SimVfs::new(1);
    let name = file_name(FileId(1), FileKind::IndexSegment);
    write_sim_file(&vfs, &name, &patched).ok()?;

    // Open once to obtain validated `doc_len_dir` and `dict_dir`, patch their block CRCs, then
    // decode the patched dict blocks to patch every referenced posting/title/position blob CRC.
    let mut opened = None;
    for (is_base, min_ts) in [
        (true, Timestamp::ZERO),
        (true, Timestamp::new(1)),
        (false, Timestamp::new(1)),
    ] {
        let seg_ref = seg_ref_from_footer(&patched, is_base, min_ts)?;
        let expect = FtsSegmentExpect {
            index: IndexId::new(1),
            table: TableId::new(1),
            columns: cols.clone(),
            is_base,
        };
        if let Ok(reader) =
            FtsSegmentReader::open_uncached(&vfs, &seg_ref, &expect, Arc::clone(&mem))
        {
            opened = Some((reader, seg_ref, expect));
            break;
        }
    }
    let (reader, seg_ref, expect) = opened?;
    for d in &reader.meta().doc_len_dir {
        patch_trailing_crc_range(&mut patched, d.block_off, d.block_len);
    }
    for b in &reader.meta().dict_dir {
        patch_trailing_crc_range(&mut patched, b.block_off, b.block_len);
    }

    let vfs2 = SimVfs::new(2);
    if write_sim_file(&vfs2, &name, &patched).is_ok()
        && let Ok(reader2) = FtsSegmentReader::open_uncached(&vfs2, &seg_ref, &expect, mem)
    {
        for bidx in 0..reader2.meta().dict_dir.len() {
            if let Ok(entries) = reader2.read_dict_block_uncached(bidx) {
                for e in entries {
                    if let rizzdb_index::segment::fulltext::format::FtsAllRef::Range {
                        offset,
                        len,
                        pos_offset,
                        pos_len,
                        ..
                    } = e.all
                    {
                        patch_trailing_crc_range(&mut patched, offset, len);
                        patch_trailing_crc_range(&mut patched, pos_offset, pos_len);
                    }
                    if let Some(rizzdb_index::segment::fulltext::format::FtsTitleRef::Range {
                        offset,
                        len,
                        ..
                    }) = e.title
                    {
                        patch_trailing_crc_range(&mut patched, offset, len);
                    }
                }
            }
        }
    }
    Some(patched)
}

fn exercise_fts_segment(reader: Arc<FtsSegmentReader>) {
    let meta = reader.meta();
    let _ = meta.doc_count_delta;
    let _ = meta.total_doc_len_delta;
    let _ = reader.verify_all_blocks();
    let _ = reader.doc_len(0);
    let _ = reader.doc_len(1);
    let _ = reader.lookup_term("alpha");
    let snap = FtsSnapshot {
        index: meta.index,
        table: meta.table,
        columns: meta.columns.clone(),
        base: if meta.is_base {
            Some(Arc::clone(&reader))
        } else {
            None
        },
        deltas: if meta.is_base {
            Vec::new()
        } else {
            vec![Arc::clone(&reader)]
        },
        frozen: Vec::new(),
        active: FtsDelta::empty(),
        lower: meta.lower_ts,
        upper: meta.max_ts,
    };
    let res = rizzdb_core::ctx::Unmetered { micros: 0 };
    let _ = snap.search("alpha", None, 5, &res);
    let _ = snap.search("wi*", None, 5, &res);
    let _ = snap.search("alphz", None, 5, &res);
    let _ = snap.search("\"alpha beta\"", None, 5, &res);
    let _ = snap.search_top_k("alpha beta", None, 3, &res);
}

fn try_decode_fts_seg(bytes: &[u8]) -> bool {
    let vfs = SimVfs::new(1);
    let mem = rizzdb_core::MemoryManager::unlimited();
    let name = file_name(FileId(1), FileKind::IndexSegment);
    if write_sim_file(&vfs, &name, bytes).is_err() {
        return false;
    }
    let cols = vec![ColumnId::new(1), ColumnId::new(2)];
    for (is_base, min_ts) in [
        (true, Timestamp::ZERO),
        (true, Timestamp::new(1)),
        (false, Timestamp::new(1)),
    ] {
        let Some(seg_ref) = seg_ref_from_footer(bytes, is_base, min_ts) else {
            return false;
        };
        let expect = FtsSegmentExpect {
            index: IndexId::new(1),
            table: TableId::new(1),
            columns: cols.clone(),
            is_base,
        };
        if let Ok(reader) =
            FtsSegmentReader::open_uncached(&vfs, &seg_ref, &expect, Arc::clone(&mem))
        {
            exercise_fts_segment(Arc::new(reader));
            return true;
        }
    }
    false
}

/// Decodes and exercises a baseline full-text `.seg` seed, returning `true` if opened cleanly.
pub fn decode_fts_seg_seed(data: &[u8]) -> bool {
    try_decode_fts_seg(data)
}

/// Fuzzes full-text `.seg` (`RZSEG\0\0\x01`, `IndexSegmentFamily::Fulltext`) decoding plus
/// dictionary block, 64-bit posting+TF blob, lazy positions blob, doc-length blocks, phrase
/// search, prefix, Levenshtein-1 typo automaton, and Block-Max WAND Okapi BM25 evaluation over
/// raw and CRC32C-recomputed inputs (including inner block CRCs so mutations reach
/// `decode_candidates_varint`).
pub fn fuzz_fts_bytes(data: &[u8]) {
    if data.len() > MAX_FUZZ_DECODER_BYTES {
        return;
    }
    let mem = rizzdb_core::MemoryManager::unlimited();
    let _ = rizzdb_index::segment::fulltext::decode_posting64_blob("fuzz.seg", data, &mem);
    let _ = rizzdb_index::segment::fulltext::decode_positions64_blob_metered(
        "fuzz.seg",
        data,
        &mem,
        rizzdb_core::MemoryClass::Query,
    );
    if data.len() >= 5 {
        let mut blob = data.to_vec();
        let len = blob.len() as u32;
        patch_trailing_crc_range(&mut blob, 0, len);
        let _ = rizzdb_index::segment::fulltext::decode_posting64_blob("fuzz.seg", &blob, &mem);
        let _ = rizzdb_index::segment::fulltext::decode_positions64_blob_metered(
            "fuzz.seg",
            &blob,
            &mem,
            rizzdb_core::MemoryClass::Query,
        );
    }

    let _ = try_decode_fts_seg(data);
    if let Some(patched) = patch_fts_inner_block_crcs(data) {
        let _ = try_decode_fts_seg(&patched);
    } else if let Some(patched) = patch_seg_envelope_crcs(data, IndexSegmentFamily::Fulltext) {
        let _ = try_decode_fts_seg(&patched);
    }
}

fn exercise_jbm_segment(reader: Arc<JsonBitmapSegmentReader>) {
    let _ = reader.verify_all_blocks();
    let meta = reader.meta();
    let snap = JsonBitmapSnapshot {
        index: meta.index,
        table: meta.table,
        column: meta.column,
        base: if meta.is_base {
            Some(Arc::clone(&reader))
        } else {
            None
        },
        deltas: if meta.is_base {
            Vec::new()
        } else {
            vec![Arc::clone(&reader)]
        },
        frozen: Vec::new(),
        active: JsonBitmapDelta::empty(),
        lower: meta.lower_ts,
        upper: meta.max_ts,
    };
    let all = unbounded_range();
    let _ = snap.stats();
    let _ = snap.match_values(
        "brand",
        &[Value::text("acme"), Value::Int64(1), Value::float(1.0)],
        &rizzdb_core::ctx::Unmetered { micros: 0 },
    );
    let _ = snap.match_range(
        "price",
        DataType::Int64,
        &all,
        &rizzdb_core::ctx::Unmetered { micros: 0 },
    );
    let _ = snap.match_range(
        "tags",
        DataType::Text,
        &all,
        &rizzdb_core::ctx::Unmetered { micros: 0 },
    );
}

fn patch_jbm_inner_block_crcs(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut patched = patch_seg_envelope_crcs(bytes, IndexSegmentFamily::JsonBitmap)?;
    let mem = rizzdb_core::MemoryManager::unlimited();
    let vfs = SimVfs::new(1);
    let name = file_name(FileId(1), FileKind::IndexSegment);
    write_sim_file(&vfs, &name, &patched).ok()?;
    for (is_base, min_ts) in [
        (true, Timestamp::ZERO),
        (false, Timestamp::new(1)),
        (false, Timestamp::new(10)),
    ] {
        let seg_ref = seg_ref_from_footer(&patched, is_base, min_ts)?;
        let expect = JsonSegmentExpect {
            index: IndexId::new(1),
            table: TableId::new(1),
            column: ColumnId::new(1),
            is_base,
        };
        if let Ok(reader) =
            JsonBitmapSegmentReader::open_uncached(&vfs, &seg_ref, &expect, Arc::clone(&mem))
        {
            for b in reader
                .meta()
                .add_blocks
                .iter()
                .chain(&reader.meta().del_blocks)
            {
                patch_trailing_crc_range(&mut patched, b.offset, b.len.saturating_add(4));
            }
            return Some(patched);
        }
    }
    Some(patched)
}

fn try_decode_jbm_seg(bytes: &[u8]) -> bool {
    let vfs = SimVfs::new(1);
    let mem = rizzdb_core::MemoryManager::unlimited();
    let name = file_name(FileId(1), FileKind::IndexSegment);
    if write_sim_file(&vfs, &name, bytes).is_err() {
        return false;
    }
    for (is_base, min_ts) in [
        (true, Timestamp::ZERO),
        (false, Timestamp::new(1)),
        (false, Timestamp::new(10)),
    ] {
        let Some(seg_ref) = seg_ref_from_footer(bytes, is_base, min_ts) else {
            return false;
        };
        let expect = JsonSegmentExpect {
            index: IndexId::new(1),
            table: TableId::new(1),
            column: ColumnId::new(1),
            is_base,
        };
        if let Ok(reader) =
            JsonBitmapSegmentReader::open_uncached(&vfs, &seg_ref, &expect, Arc::clone(&mem))
        {
            exercise_jbm_segment(Arc::new(reader));
            return true;
        }
    }
    false
}

/// Decodes and exercises a baseline JSON path bitmap `.seg` seed, returning `true` if opened cleanly.
pub fn decode_jbm_seg_seed(data: &[u8]) -> bool {
    try_decode_jbm_seg(data)
}

/// Fuzzes JSON path bitmap `.seg` (`RZSEG\0\0\x01`, `IndexSegmentFamily::JsonBitmap`) decoding
/// and path/value/range queries over raw and CRC32C-recomputed inputs.
pub fn fuzz_jbm_bytes(data: &[u8]) {
    if data.len() > MAX_FUZZ_DECODER_BYTES {
        return;
    }
    let _ = try_decode_jbm_seg(data);
    if let Some(patched) = patch_jbm_inner_block_crcs(data) {
        let _ = try_decode_jbm_seg(&patched);
    } else if let Some(patched) = patch_seg_envelope_crcs(data, IndexSegmentFamily::JsonBitmap) {
        let _ = try_decode_jbm_seg(&patched);
    }
}

fn patch_idx_inner_block_crcs(bytes: &[u8], expects: &[BitmapSegmentExpect]) -> Option<Vec<u8>> {
    let mut patched = patch_seg_envelope_crcs(bytes, IndexSegmentFamily::Bitmap)?;
    let mem = rizzdb_core::MemoryManager::unlimited();
    let vfs = SimVfs::new(1);
    let name = file_name(FileId(1), FileKind::IndexSegment);
    write_sim_file(&vfs, &name, &patched).ok()?;
    for expect in expects {
        for (is_base, min_ts) in [(true, Timestamp::ZERO), (false, Timestamp::new(1))] {
            let seg_ref = seg_ref_from_footer(&patched, is_base, min_ts)?;
            if let Ok(reader) =
                BitmapSegmentReader::open_uncached(&vfs, &seg_ref, expect, Arc::clone(&mem))
            {
                for p in &reader.meta().positions {
                    for b in p.add_blocks.iter().chain(&p.del_blocks) {
                        patch_trailing_crc_range(&mut patched, b.offset, b.len.saturating_add(4));
                    }
                    for level in &p.level_trees {
                        for node in level {
                            patch_trailing_crc_range(
                                &mut patched,
                                node.offset,
                                node.len.saturating_add(4),
                            );
                        }
                    }
                }
                return Some(patched);
            }
        }
    }
    Some(patched)
}

fn bitmap_seg_expects() -> [BitmapSegmentExpect; 2] {
    let unbanded_def = IndexDef {
        id: IndexId::new(1),
        name: "idx_cat_active".to_owned(),
        table: TableId::new(1),
        kind: IndexKind::Bitmap {
            columns: vec![
                BitmapColumn {
                    column: ColumnId::new(1),
                    bands: None,
                },
                BitmapColumn {
                    column: ColumnId::new(2),
                    bands: None,
                },
            ],
        },
    };
    let bands = Bands::new(
        DataType::Int64,
        vec![Value::Int64(10), Value::Int64(50), Value::Int64(100)],
    )
    .expect("valid bands");
    let banded_def = IndexDef {
        id: IndexId::new(2),
        name: "idx_qty_bands".to_owned(),
        table: TableId::new(1),
        kind: IndexKind::Bitmap {
            columns: vec![BitmapColumn {
                column: ColumnId::new(3),
                bands: Some(bands.clone()),
            }],
        },
    };
    [
        BitmapSegmentExpect {
            def: unbanded_def,
            positions: vec![
                PositionHeader {
                    column: ColumnId::new(1),
                    data_type: DataType::Text,
                    bands: None,
                },
                PositionHeader {
                    column: ColumnId::new(2),
                    data_type: DataType::Bool,
                    bands: None,
                },
            ],
        },
        BitmapSegmentExpect {
            def: banded_def,
            positions: vec![PositionHeader {
                column: ColumnId::new(3),
                data_type: DataType::Int64,
                bands: Some(bands),
            }],
        },
    ]
}

fn try_decode_bitmap_seg(bytes: &[u8], expects: &[BitmapSegmentExpect]) -> bool {
    let vfs = SimVfs::new(1);
    let mem = rizzdb_core::MemoryManager::unlimited();
    let name = file_name(FileId(1), FileKind::IndexSegment);
    if write_sim_file(&vfs, &name, bytes).is_err() {
        return false;
    }
    for expect in expects {
        for (is_base, min_ts) in [(true, Timestamp::ZERO), (false, Timestamp::new(1))] {
            let Some(seg_ref) = seg_ref_from_footer(bytes, is_base, min_ts) else {
                return false;
            };
            if let Ok(reader) =
                BitmapSegmentReader::open_uncached(&vfs, &seg_ref, expect, Arc::clone(&mem))
            {
                let reader = Arc::new(reader);
                let meta = reader.meta();
                let snap = BitmapSnapshot {
                    index: meta.index,
                    table: meta.table,
                    positions: expect.positions.clone(),
                    base: if meta.is_base {
                        Some(Arc::clone(&reader))
                    } else {
                        None
                    },
                    deltas: if meta.is_base {
                        Vec::new()
                    } else {
                        vec![Arc::clone(&reader)]
                    },
                    frozen: Vec::new(),
                    active: BitmapDelta::empty(expect.positions.len()),
                    lower: meta.lower_ts,
                    upper: meta.max_ts,
                };
                let _ = snap.live_rows_at_upper();
                let empty = Candidates::new();
                for p in 0..expect.positions.len() {
                    let _ = snap.clean_value_counts(
                        p,
                        None,
                        &empty,
                        &rizzdb_core::ctx::Unmetered { micros: 0 },
                    );
                }
                let _ = snap.effective_bitmap_at_upper(0, &Value::text("books"));
                let _ = snap.effective_bitmap_at_upper(0, &Value::Int64(0));
                let _ = snap.range_candidates(
                    0,
                    std::ops::Bound::Unbounded,
                    std::ops::Bound::Unbounded,
                    meta.max_ts,
                    &rizzdb_core::ctx::Unmetered { micros: 0 },
                );
                let _ = reader.verify_all_blocks();
                return true;
            }
        }
    }
    false
}

/// Decodes and exercises a baseline bitmap `.seg` seed, returning `true` if opened cleanly.
pub fn decode_idx_seg_seed(data: &[u8]) -> bool {
    try_decode_bitmap_seg(data, &bitmap_seg_expects())
}

/// Fuzzes bitmap `.seg` (`RZSEG\0\0\x01`, `IndexSegmentFamily::Bitmap`) decoding, block reads,
/// and signed-delta evaluation over raw and CRC32C-recomputed inputs.
pub fn fuzz_idx_bytes(data: &[u8]) {
    if data.len() > MAX_FUZZ_DECODER_BYTES {
        return;
    }
    let expects = bitmap_seg_expects();
    let _ = try_decode_bitmap_seg(data, &expects);
    if let Some(patched) = patch_idx_inner_block_crcs(data, &expects) {
        let _ = try_decode_bitmap_seg(&patched, &expects);
    } else if let Some(patched) = patch_seg_envelope_crcs(data, IndexSegmentFamily::Bitmap) {
        let _ = try_decode_bitmap_seg(&patched, &expects);
    }
}

fn patch_wal_segment_crcs(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < WAL_HEADER_LEN {
        return None;
    }
    let mut out = data.to_vec();
    out[0..7].copy_from_slice(&SEGMENT_MAGIC);
    out[7] = SEGMENT_FORMAT;
    out[8..16].copy_from_slice(&1u64.to_le_bytes());
    let salt = u64::from_le_bytes(out[16..24].try_into().expect("8"));
    let hcrc = crc32c(&out[..24]);
    out[24..28].copy_from_slice(&hcrc.to_le_bytes());

    let salt_seed = crc32c(&salt.to_le_bytes());
    let mut at = WAL_HEADER_LEN;
    while at + 16 <= out.len() {
        let rem = out.len() - (at + 16);
        let raw_len = u32::from_le_bytes(out[at..at + 4].try_into().expect("4")) as usize;
        let plen = if raw_len <= rem { raw_len } else { rem };
        out[at..at + 4].copy_from_slice(&(plen as u32).to_le_bytes());
        let len_le: [u8; 4] = out[at..at + 4].try_into().expect("4");
        let synced_le: [u8; 8] = out[at + 8..at + 16].try_into().expect("8");
        let payload_end = at + 16 + plen;
        let c1 = crc32c_append(crc32c_append(salt_seed, &len_le), &synced_le);
        let fcrc = crc32c_append(c1, &out[at + 16..payload_end]);
        out[at + 4..at + 8].copy_from_slice(&fcrc.to_le_bytes());
        at = payload_end;
        if plen == 0 {
            break;
        }
    }
    Some(out)
}

fn try_scan_wal_segment(bytes: &[u8]) -> usize {
    let vfs = SimVfs::new(1);
    let name = segment_name(Timestamp::new(1));
    if write_sim_file(&vfs, &name, bytes).is_err() {
        return 0;
    }
    let _ = frames_end(&vfs, &name);
    let Ok(scan) = read_wal(&vfs, Timestamp::ZERO) else {
        return 0;
    };
    let mut meta = DurableMeta::default();
    let records = scan.entries.len();
    for entry in &scan.entries {
        if meta.validate(&entry.record).is_ok() {
            meta.apply(&entry.record);
        }
    }
    records
}

/// Fuzzes WAL record decoding (`decode_record`), segment header classification, and multi-frame
/// salted WAL segment scanning (`read_wal`, `frames_end`, `DurableMeta::validate`) over raw and
/// CRC32C-recomputed inputs.
pub fn fuzz_wal_bytes(data: &[u8]) {
    if data.len() > MAX_FUZZ_DECODER_BYTES {
        return;
    }
    if let Ok(rec) = decode_record(data) {
        let meta = DurableMeta::default();
        let _ = meta.validate(&rec);
    }
    let _ = SegmentHeader::parse(data);
    let _ = try_scan_wal_segment(data);
    if let Some(patched) = patch_wal_segment_crcs(data) {
        let _ = SegmentHeader::parse(&patched);
        let _ = try_scan_wal_segment(&patched);
    }
}

fn patch_manifest_v9_crcs(data: &[u8]) -> Option<Vec<u8>> {
    const FIXED_NO_CRC: usize = 8 + 8 + 8 + 8 + 8 + 4;
    if data.len() < FIXED_NO_CRC + 4 {
        return None;
    }
    let mut out = data.to_vec();
    out[0..8].copy_from_slice(&MANIFEST_V10_MAGIC);
    let salt = u64::from_le_bytes(out[8..16].try_into().expect("8"));
    out[16..24].copy_from_slice(&1u64.to_le_bytes());

    let snap_end = {
        let mut r = Reader::new(&out);
        let _ = r.bytes(FIXED_NO_CRC - 4).ok()?;
        let count = r.count(6).ok()?;
        for _ in 0..count {
            let _ = r.bytes(2).ok()?;
            let len = r.u32().ok()? as usize;
            let _ = r.bytes(len).ok()?;
        }
        let _ = r.bytes(4).ok()?;
        out.len() - r.remaining()
    };
    let scrc = crc32c(&out[..snap_end - 4]);
    out[snap_end - 4..snap_end].copy_from_slice(&scrc.to_le_bytes());

    let mut at = snap_end;
    let mut seq = 1u64;
    while at + EDIT_HEADER_LEN <= out.len() {
        let rem = out.len() - (at + EDIT_HEADER_LEN);
        out[at..at + 8].copy_from_slice(&salt.to_le_bytes());
        out[at + 8..at + 16].copy_from_slice(&seq.to_le_bytes());
        let raw_len = u32::from_le_bytes(out[at + 16..at + 20].try_into().expect("4")) as usize;
        let plen = if raw_len <= rem { raw_len } else { rem };
        out[at + 16..at + 20].copy_from_slice(&(plen as u32).to_le_bytes());
        let mut digest = crc32c(&out[at..at + 20]);
        let end = at + EDIT_HEADER_LEN + plen;
        digest = crc32c_append(digest, &out[at + EDIT_HEADER_LEN..end]);
        out[at + 20..at + 24].copy_from_slice(&digest.to_le_bytes());
        at = end;
        seq += 1;
        if plen == 0 {
            break;
        }
    }
    Some(out)
}

/// Fuzzes `ManifestV2` (`RZMAN\0\0\x09` snapshot + salted `ManifestEdit` frames) over raw and
/// CRC32C-recomputed inputs.
pub fn fuzz_manifest_bytes(data: &[u8]) {
    if data.len() > MAX_FUZZ_DECODER_BYTES {
        return;
    }
    let name = "MANIFEST-00000000000000000001";
    let _ = ManifestEdit::decode(data);
    if let ManifestDecode::Valid(m) = ManifestV2::decode_outcome(name, data) {
        let _ = m.check();
        let _ = m.min_replay_from();
    }
    if let Some(patched) = patch_manifest_v9_crcs(data)
        && let ManifestDecode::Valid(m) = ManifestV2::decode_outcome(name, &patched)
    {
        let _ = m.check();
        let _ = m.min_replay_from();
        let _ = m.encode(7);
    }
}

// ---------------------------------------------------------------------------------------------
// Deterministic baseline seed-corpus generators (used to generate & verify `fuzz/corpus/*`)
// ---------------------------------------------------------------------------------------------

fn make_vc_seed(spec: ColumnSpec, values: &[Value]) -> (Encoding, Vec<u8>) {
    let mut col = Column::with_capacity(spec.data_type, values.len());
    for v in values {
        col.push(v);
    }
    let mut chunk_bytes = Vec::new();
    let enc = encode_slot(spec, &col, &mut chunk_bytes);
    let puts = u16::try_from(values.len()).expect("seed puts fits u16");
    let mut out = Vec::with_capacity(5 + chunk_bytes.len());
    out.extend_from_slice(&VALUE_CHUNK_SEED_MAGIC);
    out.push(code_from_spec(spec));
    out.extend_from_slice(&puts.to_le_bytes());
    out.extend_from_slice(&chunk_bytes);
    (enc, out)
}

/// Builds valid baseline seeds for `lsm_run`, covering all 11 `ValueChunk` [`Encoding`] variants
/// plus real engine-written Format-3/LZ4 row/key/ordered-index runs and Format-2 column-group runs.
pub fn seed_corpus_lsm_run() -> Vec<(&'static str, Vec<u8>)> {
    let mut seeds = Vec::new();

    // 1. All 11 ValueChunk encodings.
    let (_, for_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: true,
        },
        &[
            Value::Int64(19),
            Value::Null,
            Value::Int64(-5),
            Value::Int64(104),
            Value::Int64(42),
            Value::Int64(7),
            Value::Int64(88),
            Value::Int64(3),
        ],
    );
    seeds.push(("vc_for", for_seed));

    let (_, float_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Float64,
            nullable: true,
        },
        &[
            Value::Float64(F64::new(std::f64::consts::PI)),
            Value::Null,
            Value::Float64(F64::new(-1e12)),
        ],
    );
    seeds.push(("vc_float", float_seed));

    let (_, bool_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Bool,
            nullable: false,
        },
        &[
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(true),
            Value::Bool(false),
        ],
    );
    seeds.push(("vc_bool", bool_seed));

    let dict_vals: Vec<Value> = (0..40)
        .map(|i| match i % 3 {
            0 => Value::text("north"),
            1 => Value::text("south"),
            _ => Value::text("west"),
        })
        .collect();
    let (_, dict_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Text,
            nullable: false,
        },
        &dict_vals,
    );
    seeds.push(("vc_dict", dict_seed));

    let (_, plain_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Text,
            nullable: true,
        },
        &[
            Value::text("alpha-1"),
            Value::Null,
            Value::text("bravo-2"),
            Value::text("charlie-3"),
        ],
    );
    seeds.push(("vc_plain", plain_seed));

    let rle_bool_vals: Vec<Value> = (0..256).map(|i| Value::Bool(i < 128)).collect();
    let (rle_bool_enc, rle_bool_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Bool,
            nullable: false,
        },
        &rle_bool_vals,
    );
    assert_eq!(rle_bool_enc, Encoding::Rle);
    seeds.push(("vc_rle", rle_bool_seed));

    let rle_i64_vals: Vec<Value> = (0..256)
        .map(|i| match i / 64 {
            0 => Value::Int64(1_000),
            1 => Value::Int64(-50_000),
            2 => Value::Int64(999_999),
            _ => Value::Int64(42),
        })
        .collect();
    let (_, rle_i64_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: false,
        },
        &rle_i64_vals,
    );
    seeds.push(("vc_rle_i64", rle_i64_seed));

    let fsst_vals: Vec<Value> = (0..28)
        .map(|i| {
            let s =
                format!("https://shop.rizzdb.dev/api/v2/catalog/products/sku-unique-{i:04}-detail");
            Value::text(&s)
        })
        .collect();
    let (_, fsst_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Text,
            nullable: false,
        },
        &fsst_vals,
    );
    seeds.push(("vc_fsst", fsst_seed));

    let dict_fsst_vals: Vec<Value> = (0..96)
        .map(|i| {
            let bucket = i % 16;
            let s = format!(
                "https://shop.rizzdb.dev/departments/electronics-category-segment-{bucket:02}"
            );
            Value::text(&s)
        })
        .collect();
    let (_, dict_fsst_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Text,
            nullable: false,
        },
        &dict_fsst_vals,
    );
    seeds.push(("vc_dict_fsst", dict_fsst_seed));

    let json_vals: Vec<Value> = (0..16)
        .map(|i| {
            let s = format!(
                r#"{{"brand":"acme","price":{},"active":{},"tier":"t{}"}}"#,
                100 + i * 5,
                i % 2 == 0,
                i % 3
            );
            Value::Json(Json::parse(&s).expect("valid json"))
        })
        .collect();
    let (_, json_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Json,
            nullable: false,
        },
        &json_vals,
    );
    seeds.push(("vc_json_shredded", json_seed));

    let ts_dt = DataType::from_sql_name("TIMESTAMP").expect("TIMESTAMP");
    let delta2_vals: Vec<Value> = (0..64)
        .map(|i| {
            Value::timestamp_micros(1_700_000_000_000_000 + i * 1_000_000 + (i % 2))
                .expect("valid micros")
        })
        .collect();
    let (_, delta2_seed) = make_vc_seed(
        ColumnSpec {
            data_type: ts_dt,
            nullable: false,
        },
        &delta2_vals,
    );
    seeds.push(("vc_delta2", delta2_seed));

    let float_xor_vals: Vec<Value> = (0..64)
        .map(|i| Value::float(21.5 + (i as f64) * 0.125))
        .collect();
    let (_, float_xor_seed) = make_vc_seed(
        ColumnSpec {
            data_type: DataType::Float64,
            nullable: false,
        },
        &float_xor_vals,
    );
    seeds.push(("vc_float_xor", float_xor_seed));

    // 2. Engine-generated `.run` files (Format-3/4 entries + ordered index + Format-2 column run).
    for (label, row_storage) in [
        ("engine_entries", RowStorage::Lsm),
        ("engine_columns", RowStorage::Column),
    ] {
        let vfs = Arc::new(SimVfs::new(11));
        let engine = Engine::create(
            vfs.clone(),
            EngineConfig {
                row_storage,
                maintenance: Maintenance::Manual,
                lsm: crate::LsmConfig::standard(),
                ..EngineConfig::default()
            },
        )
        .expect("create engine");
        let (tid, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("items"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "cat".to_owned(),
                        data_type: DataType::Text,
                        nullable: true,
                    },
                    ColumnDef {
                        name: "score".to_owned(),
                        data_type: DataType::Float64,
                        nullable: true,
                    },
                    ColumnDef {
                        name: "doc".to_owned(),
                        data_type: DataType::Json,
                        nullable: true,
                    },
                    ColumnDef {
                        name: "flag".to_owned(),
                        data_type: DataType::Bool,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .expect("create table");
        let _ = engine
            .create_ordered_index("idx_ord", tid, vec![ColumnId::new(1)], false)
            .expect("ordered index");
        let mut tx = engine.begin();
        for i in 0..24 {
            let j = Json::parse(&format!(r#"{{"k":{i},"tag":"g{}"}}"#, i % 4)).expect("json");
            let cat = format!("category-{}", i % 4);
            tx.insert(
                tid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&cat),
                    Value::float(i as f64 * 1.5),
                    Value::Json(j),
                    Value::Bool(i % 2 == 0),
                ]),
            )
            .expect("insert");
        }
        tx.commit().expect("commit");
        engine.checkpoint().expect("checkpoint");
        let mut run_files: Vec<String> = vfs
            .list()
            .expect("list")
            .into_iter()
            .filter(|n| {
                std::path::Path::new(n)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("run"))
            })
            .collect();
        run_files.sort();
        for (idx, rf) in run_files.iter().take(3).enumerate() {
            let bytes = vfs.open_read(rf).expect("open").read_all().expect("read");
            let tag: &'static str = match (label, idx) {
                ("engine_entries", 0) => "run_entries_rows",
                ("engine_entries", 1) => "run_entries_keys",
                ("engine_entries", _) => "run_entries_ord_idx",
                ("engine_columns", 0) => "run_columns_rows",
                ("engine_columns", 1) => "run_columns_keys",
                _ => "run_columns_ord_idx",
            };
            seeds.push((tag, bytes));
        }
        engine.close().expect("close");
    }

    seeds
}

fn read_seg_bytes(vfs: &SimVfs, id: FileId) -> Vec<u8> {
    let name = file_name(id, FileKind::IndexSegment);
    vfs.open_read(&name)
        .expect("open seg")
        .read_all()
        .expect("read seg")
}

/// Builds valid baseline full-text `.seg` seeds (`RZSEG\0\0\x01`, `IndexSegmentFamily::Fulltext`):
/// empty base, singleton + multi-doc postings with a >`u32::MAX` 64-bit row ID, and a multi-block
/// front-coded dictionary.
pub fn seed_corpus_fts() -> Vec<(&'static str, Vec<u8>)> {
    let cols = [ColumnId::new(1), ColumnId::new(2)];
    let mut scratch = FtsInsertScratch::default();

    let vfs_empty = SimVfs::new(1);
    let empty = FtsDelta::empty();
    flush_fts_delta_to_segment(
        &vfs_empty,
        FileId(1),
        IndexId::new(1),
        TableId::new(1),
        &cols,
        &empty,
        true,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .expect("flush empty fts seg");

    let vfs_multi = SimVfs::new(2);
    let mut multi = FtsDelta::empty();
    for (doc_id, title, body) in [
        (
            0u64,
            "Alpha Wi-Fi 7 Router",
            "fast wireless mesh network alpha",
        ),
        (1u64, "Alpha USB-C Dock", "thunderbolt dock alpha beta"),
        (
            u64::from(u32::MAX) + 7,
            "Gamma Mechanical Keyboard",
            "tactile switches beta",
        ),
    ] {
        let doc = prepare_fts_doc(title, body, &mut scratch);
        multi.apply_row_change(
            Timestamp::new(1),
            &FtsRowChange {
                row_id: doc_id,
                old_doc_len: None,
                new_doc: Some(doc),
            },
        );
    }
    flush_fts_delta_to_segment(
        &vfs_multi,
        FileId(1),
        IndexId::new(1),
        TableId::new(1),
        &cols,
        &multi,
        true,
        Timestamp::ZERO,
        Timestamp::new(1),
    )
    .expect("flush multi fts seg");

    let vfs_mb = SimVfs::new(3);
    let mut multiblock = FtsDelta::empty();
    for i in 0..160u64 {
        let doc = prepare_fts_doc(
            &format!("Product term_{i:04} common"),
            &format!("body vocabulary token_{i:04} shared_{}", i % 5),
            &mut scratch,
        );
        multiblock.apply_row_change(
            Timestamp::new(1),
            &FtsRowChange {
                row_id: i,
                old_doc_len: None,
                new_doc: Some(doc),
            },
        );
    }
    flush_fts_delta_to_segment(
        &vfs_mb,
        FileId(1),
        IndexId::new(1),
        TableId::new(1),
        &cols,
        &multiblock,
        true,
        Timestamp::ZERO,
        Timestamp::new(1),
    )
    .expect("flush multiblock fts seg");

    vec![
        ("fts_empty", read_seg_bytes(&vfs_empty, FileId(1))),
        ("fts_multi_postings", read_seg_bytes(&vfs_multi, FileId(1))),
        ("fts_multiblock_dict", read_seg_bytes(&vfs_mb, FileId(1))),
    ]
}

/// Builds valid baseline JSON path bitmap `.seg` seeds (`RZSEG\0\0\x01`,
/// `IndexSegmentFamily::JsonBitmap`): empty base, mixed scalar types, and signed delta with
/// deletions and long-string overflow.
pub fn seed_corpus_jbm() -> Vec<(&'static str, Vec<u8>)> {
    let vfs_empty = SimVfs::new(4);
    let empty = JsonBitmapDelta::empty();
    flush_json_delta_to_segment(
        &vfs_empty,
        FileId(1),
        IndexId::new(1),
        TableId::new(1),
        ColumnId::new(1),
        &empty,
        true,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .expect("flush empty jbm seg");

    let vfs_typed = SimVfs::new(5);
    let mut typed = JsonBitmapDelta::empty();
    for (id, raw) in [
        (
            0u64,
            r#"{"brand":"acme","price":120,"active":true,"rating":4.5}"#,
        ),
        (
            1u64,
            r#"{"brand":"globex","price":80,"active":false,"tags":["a","b"]}"#,
        ),
        (
            u64::from(u32::MAX) + 2,
            r#"{"brand":"acme","price":120.0,"nested":{"tier":"gold"}}"#,
        ),
    ] {
        let j = Json::parse(raw).expect("json");
        typed.apply_row_change(
            Timestamp::new(1),
            &JsonRowChange {
                row_id: id,
                old: None,
                new: Some(PreparedJsonKeySet::from_json(Some(&j))),
            },
        );
    }
    typed.apply_row_change(
        Timestamp::new(1),
        &JsonRowChange {
            row_id: 3,
            old: None,
            new: Some(PreparedJsonKeySet::from_json(None)),
        },
    );
    flush_json_delta_to_segment(
        &vfs_typed,
        FileId(1),
        IndexId::new(1),
        TableId::new(1),
        ColumnId::new(1),
        &typed,
        true,
        Timestamp::ZERO,
        Timestamp::new(1),
    )
    .expect("flush typed jbm seg");

    let vfs_overflow = SimVfs::new(6);
    let mut overflow = JsonBitmapDelta::empty();
    let long_s = "x".repeat(1200);
    let old_j = Json::parse(r#"{"brand":"old","price":10}"#).expect("old json");
    let new_j = Json::parse(&format!(r#"{{"brand":"{long_s}","price":20}}"#)).expect("new json");
    overflow.apply_row_change(
        Timestamp::new(10),
        &JsonRowChange {
            row_id: 0,
            old: Some(PreparedJsonKeySet::from_json(Some(&old_j))),
            new: Some(PreparedJsonKeySet::from_json(Some(&new_j))),
        },
    );
    flush_json_delta_to_segment(
        &vfs_overflow,
        FileId(1),
        IndexId::new(1),
        TableId::new(1),
        ColumnId::new(1),
        &overflow,
        false,
        Timestamp::new(1),
        Timestamp::new(1),
    )
    .expect("flush overflow jbm seg");

    vec![
        ("jbm_empty", read_seg_bytes(&vfs_empty, FileId(1))),
        ("jbm_typed", read_seg_bytes(&vfs_typed, FileId(1))),
        ("jbm_overflow", read_seg_bytes(&vfs_overflow, FileId(1))),
    ]
}

/// Builds valid baseline bitmap `.seg` seeds (`RZSEG\0\0\x01`, `IndexSegmentFamily::Bitmap`)
/// matching both composite unbanded and banded [`BitmapSegmentExpect`] definitions.
pub fn seed_corpus_idx() -> Vec<(&'static str, Vec<u8>)> {
    let expects = bitmap_seg_expects();
    let rows = [
        Row::new(vec![
            Value::Int64(1),
            Value::text("books"),
            Value::Bool(true),
            Value::Int64(5),
        ]),
        Row::new(vec![
            Value::Int64(2),
            Value::text("games"),
            Value::Bool(false),
            Value::Int64(35),
        ]),
        Row::new(vec![
            Value::Int64(3),
            Value::text("books"),
            Value::Bool(true),
            Value::Int64(250),
        ]),
    ];

    let mut out = Vec::new();
    for (tag, exp) in [
        ("idx_composite_unbanded", &expects[0]),
        ("idx_banded", &expects[1]),
    ] {
        let positions = exp.def.bitmap_positions();
        let mut delta = BitmapDelta::empty(positions.len());
        let changes: Vec<BitmapRowChange> = rows
            .iter()
            .enumerate()
            .map(|(seq, row)| BitmapRowChange {
                row_seq: seq as u64,
                old_codes: None,
                new_codes: Some(
                    positions
                        .iter()
                        .map(|p| p.code_of(row.get_or(p.column.index(), &Value::Null)))
                        .collect(),
                ),
            })
            .collect();
        delta.apply_batch(Timestamp::new(10), &changes);
        let vfs = SimVfs::new(7);
        flush_delta_to_segment(
            &vfs,
            FileId(1),
            exp.def.id,
            TableId::new(1),
            exp.positions.clone(),
            &delta,
            true,
            Timestamp::ZERO,
            Timestamp::new(10),
        )
        .expect("flush bitmap seg");
        out.push((tag, read_seg_bytes(&vfs, FileId(1))));
    }
    out
}

/// Builds valid baseline WAL segment & standalone record seeds (`RZWAL\0\0\x07`).
pub fn seed_corpus_wal() -> Vec<(&'static str, Vec<u8>)> {
    let tdef = TableDef {
        id: TableId::new(1),
        name: rizzdb_core::ObjectName::in_public("items"),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "name".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(IndexId::ZERO),
        storage: TableStorage::Lsm,
        evolution: Default::default(),
        constraints: Default::default(),
    };
    let pk_idx = rizzdb_core::IndexDef {
        id: IndexId::ZERO,
        name: "items_pkey".to_owned(),
        table: TableId::new(1),
        kind: rizzdb_core::IndexKind::ordered_plain(vec![ColumnId::ZERO], vec![false], true),
    };
    let cat_rec = Record::Catalog(CatalogRecord {
        commit_ts: Timestamp::new(1),
        catalog_version: rizzdb_core::CatalogVersion::new(1),
        change: CatalogChange::CreateTableWithIndexes {
            table: tdef,
            indexes: vec![pk_idx],
        },
    });
    let commit_rec = Record::Commit(CommitRecord {
        txn_id: rizzdb_core::TxnId::new(1),
        commit_ts: Timestamp::new(2),
        catalog_version: rizzdb_core::CatalogVersion::new(1),
        mutations: vec![
            RowMutation {
                table: TableId::new(1),
                row_id: rizzdb_core::RowId { sequence: 0 },
                op: MutationOp::Put(Row::new(vec![Value::Int64(1), Value::text("one")])),
            },
            RowMutation {
                table: TableId::new(1),
                row_id: rizzdb_core::RowId { sequence: 0 },
                op: MutationOp::Delete,
            },
        ],
    });
    let p1 = encode_record(&cat_rec);
    let p2 = encode_record(&commit_rec);

    let hdr = SegmentHeader::new(Timestamp::new(1), 0x5249_5A5A_CAFE_BEEF);
    let mut seg = hdr.encode();
    seg.extend_from_slice(&hdr.frame(&p1, Timestamp::ZERO));
    seg.extend_from_slice(&hdr.frame(&p2, Timestamp::new(1)));

    vec![
        ("wal_segment_ddl_dml", seg),
        ("wal_raw_catalog_record", p1),
        ("wal_raw_commit_record", p2),
    ]
}

/// Builds valid baseline `ManifestV2` (`RZMAN\0\0\x0a`) snapshot and snapshot+edit-log seeds.
pub fn seed_corpus_manifest() -> Vec<(&'static str, Vec<u8>)> {
    let salt = 0x1234_5678_9ABC_DEF0u64;
    let sys_file = FileRef {
        id: FileId(1),
        len: 128,
        footer_crc: 0xAABB_CCDD,
    };
    let run_file = FileRef {
        id: FileId(2),
        len: 512,
        footer_crc: 0x1122_3344,
    };
    let key_file = FileRef {
        id: FileId(3),
        len: 256,
        footer_crc: 0x5566_7788,
    };
    let idx_file = FileRef {
        id: FileId(4),
        len: 320,
        footer_crc: 0x99AA_BBCC,
    };
    let mut tables = BTreeMap::new();
    tables.insert(
        TableId::new(1),
        TableComponent::Lsm(LsmEntry {
            table: TableId::new(1),
            replay_from: Timestamp::new(10),
            next_sequence: 5,
            live_bytes: 200,
            rows: LsmTree {
                levels: vec![vec![RunRef {
                    file: run_file,
                    entries: 5,
                    data_bytes: 200,
                    min_ts: Timestamp::new(1),
                    max_ts: Timestamp::new(10),
                    min_key: Box::from([0, 0, 0, 0, 0, 0, 0, 0]),
                    max_key: Box::from([0, 0, 0, 0, 0, 0, 0, 4]),
                }]],
            },
            indexes: vec![rizzdb_log::manifest::IndexTreeEntry {
                index: IndexId::ZERO,
                state: rizzdb_log::manifest::IndexTreeState::Backfilled,
                tree: LsmTree {
                    levels: vec![vec![RunRef {
                        file: key_file,
                        entries: 5,
                        data_bytes: 40,
                        min_ts: Timestamp::new(1),
                        max_ts: Timestamp::new(10),
                        min_key: Box::from([1u8; 9]),
                        max_key: Box::from([9u8; 9]),
                    }]],
                },
            }],
        }),
    );
    let mut derived = BTreeMap::new();
    derived.insert(
        RepKey::Index(IndexId::new(1)),
        DerivedState::Persisted(DerivedEntry {
            replay_from: Timestamp::new(10),
            file: idx_file,
        }),
    );
    let mut index_segments = BTreeMap::new();
    let bmp_base = IndexSegmentRef {
        file: FileRef {
            id: FileId(10),
            len: 640,
            footer_crc: 0x1010_2020,
        },
        is_base: true,
        min_ts: Timestamp::ZERO,
        max_ts: Timestamp::new(8),
        row_count: 100,
    };
    let bmp_delta = IndexSegmentRef {
        file: FileRef {
            id: FileId(11),
            len: 256,
            footer_crc: 0x1111_2222,
        },
        is_base: false,
        min_ts: Timestamp::new(9),
        max_ts: Timestamp::new(10),
        row_count: 12,
    };
    index_segments.insert(
        IndexId::new(2),
        rizzdb_log::manifest::IndexSegmentsEntry {
            index: IndexId::new(2),
            table: TableId::new(1),
            family: rizzdb_log::manifest::IndexSegmentFamily::Bitmap,
            replay_from: Timestamp::new(10),
            base: Some(bmp_base),
            deltas: vec![bmp_delta],
        },
    );
    index_segments.insert(
        IndexId::new(3),
        rizzdb_log::manifest::IndexSegmentsEntry {
            index: IndexId::new(3),
            table: TableId::new(1),
            family: rizzdb_log::manifest::IndexSegmentFamily::JsonBitmap,
            replay_from: Timestamp::new(10),
            base: Some(IndexSegmentRef {
                file: FileRef {
                    id: FileId(12),
                    len: 512,
                    footer_crc: 0x1212_3434,
                },
                is_base: true,
                min_ts: Timestamp::ZERO,
                max_ts: Timestamp::new(10),
                row_count: 80,
            }),
            deltas: Vec::new(),
        },
    );
    index_segments.insert(
        IndexId::new(4),
        rizzdb_log::manifest::IndexSegmentsEntry {
            index: IndexId::new(4),
            table: TableId::new(1),
            family: rizzdb_log::manifest::IndexSegmentFamily::Fulltext,
            replay_from: Timestamp::new(10),
            base: Some(IndexSegmentRef {
                file: FileRef {
                    id: FileId(13),
                    len: 768,
                    footer_crc: 0x1313_4545,
                },
                is_base: true,
                min_ts: Timestamp::ZERO,
                max_ts: Timestamp::new(10),
                row_count: 90,
            }),
            deltas: Vec::new(),
        },
    );

    let mut blobs = BTreeMap::new();
    blobs.insert(
        FileId(20),
        rizzdb_log::manifest::BlobEntry {
            table: TableId::new(1),
            file: FileRef {
                id: FileId(20),
                len: 4096,
                footer_crc: 0x2020_BEEF,
            },
            created_ts: Timestamp::new(5),
        },
    );
    blobs.insert(
        FileId(21),
        rizzdb_log::manifest::BlobEntry {
            table: TableId::new(1),
            file: FileRef {
                id: FileId(21),
                len: 8192,
                footer_crc: 0x2121_CAFE,
            },
            created_ts: Timestamp::new(9),
        },
    );

    let m = ManifestV2 {
        n: 1,
        checkpoint_ts: Timestamp::new(10),
        next_file_id: FileId(64),
        system: SystemEntry {
            replay_from: Timestamp::new(10),
            file: Some(sys_file),
        },
        tables,
        derived,
        index_segments,
        blobs,
    };
    let snap = m.encode(salt).expect("valid snapshot");

    let edit = ManifestEdit::new(vec![
        EditOp::Checkpoint {
            checkpoint_ts: Timestamp::new(15),
            system: FileRef {
                id: FileId(5),
                len: 160,
                footer_crc: 0xDEAD_BEEF,
            },
        },
        EditOp::IndexSegments {
            index: IndexId::new(2),
            edit: rizzdb_log::manifest::IndexSegmentsEdit::Flush {
                table: TableId::new(1),
                family: rizzdb_log::manifest::IndexSegmentFamily::Bitmap,
                segment: IndexSegmentRef {
                    file: FileRef {
                        id: FileId(22),
                        len: 300,
                        footer_crc: 0x2222_3333,
                    },
                    is_base: false,
                    min_ts: Timestamp::new(11),
                    max_ts: Timestamp::new(15),
                    row_count: 5,
                },
                replay_from: Timestamp::new(15),
            },
        },
        EditOp::AddBlobs {
            blobs: vec![rizzdb_log::manifest::BlobEntry {
                table: TableId::new(1),
                file: FileRef {
                    id: FileId(23),
                    len: 2048,
                    footer_crc: 0x2323_F00D,
                },
                created_ts: Timestamp::new(14),
            }],
        },
    ]);
    let edit_payload = edit.encode();
    let mut with_edit = snap.clone();
    let mut ehdr = [0u8; EDIT_HEADER_LEN];
    ehdr[0..8].copy_from_slice(&salt.to_le_bytes());
    ehdr[8..16].copy_from_slice(&1u64.to_le_bytes());
    ehdr[16..20].copy_from_slice(&(edit_payload.len() as u32).to_le_bytes());
    let mut digest = crc32c(&ehdr[..20]);
    digest = crc32c_append(digest, &edit_payload);
    ehdr[20..24].copy_from_slice(&digest.to_le_bytes());
    with_edit.extend_from_slice(&ehdr);
    with_edit.extend_from_slice(&edit_payload);

    vec![
        ("manifest_v9_snapshot", snap),
        ("manifest_v9_with_edit", with_edit),
        ("manifest_raw_edit_payload", edit_payload),
    ]
}

/// Fuzzing entrypoint for `.blb` out-of-row blob files (`ADR-0089`): exercises `BlobFooter::decode`,
/// `validate_blob_file_unreferenced`, `verify_blob_file_full`, and `read_blob` on both raw bytes
/// and a footer-CRC-recomputed copy so mutations reach chunk and payload validation.
pub fn fuzz_blob_bytes(data: &[u8]) {
    use rizzdb_core::{BlobKind, BlobRef};
    use rizzdb_log::blob::{
        BLOB_FOOTER_LEN, BlobFooter, validate_blob_file_unreferenced, verify_blob_file_full,
    };

    let data = &data[..data.len().min(MAX_FUZZ_DECODER_BYTES)];
    let _ = BlobFooter::decode(data);

    let run_once = |bytes: &[u8]| {
        let vfs = SimVfs::new(0xB10B_0001);
        let id = FileId(1);
        let name = file_name(id, FileKind::Blob);
        if write_sim_file(&vfs, &name, bytes).is_err() {
            return;
        }
        let footer_crc = if bytes.len() >= 4 {
            u32::from_le_bytes([
                bytes[bytes.len() - 4],
                bytes[bytes.len() - 3],
                bytes[bytes.len() - 2],
                bytes[bytes.len() - 1],
            ])
        } else {
            0
        };
        let expected = FileRef {
            id,
            len: bytes.len() as u64,
            footer_crc,
        };
        let _ = validate_blob_file_unreferenced(&vfs, id);
        let _ = verify_blob_file_full(&vfs, expected);
        let (hdr_len, hdr_crc) = if let Some(hdr) =
            bytes.get(rizzdb_log::files::HEADER_LEN..rizzdb_log::files::HEADER_LEN + 24)
        {
            let payload_len = u64::from_le_bytes(hdr[8..16].try_into().expect("8 bytes"));
            let payload_crc = u32::from_le_bytes(hdr[16..20].try_into().expect("4 bytes"));
            (payload_len.min(u32::MAX as u64) as u32, payload_crc)
        } else {
            (bytes.len().min(u32::MAX as usize) as u32, 0)
        };
        for kind in [
            BlobKind::Text,
            BlobKind::Json,
            BlobKind::Bytes,
            BlobKind::Array,
        ] {
            let bref = BlobRef {
                file_id: id.0,
                offset: rizzdb_log::files::HEADER_LEN as u64,
                len: hdr_len,
                crc: hdr_crc,
            };
            let _ = rizzdb_log::blob::read_blob_metered(
                &vfs,
                kind,
                bref,
                &rizzdb_core::MemoryManager::unlimited(),
            );
        }
    };

    run_once(data);
    if data.len() >= rizzdb_log::files::HEADER_LEN + BLOB_FOOTER_LEN {
        let mut patched = data.to_vec();
        let footer_start = patched.len() - BLOB_FOOTER_LEN;
        patched[footer_start + 24..footer_start + 28]
            .copy_from_slice(&rizzdb_log::blob::BLOB_FOOTER_MAGIC);
        let fcrc = crc32c(&patched[footer_start..footer_start + 28]);
        patched[footer_start + 28..footer_start + 32].copy_from_slice(&fcrc.to_le_bytes());
        run_once(&patched);
    }
}

/// Builds valid baseline `.blb` out-of-row blob file seeds (`Text`, `Json`, `Bytes`, multi-record).
pub fn seed_corpus_blob() -> Vec<(&'static str, Vec<u8>)> {
    use rizzdb_core::BlobKind;
    use rizzdb_log::blob::BlobFileWriter;

    let vfs = SimVfs::new(0xB10B_5EED);
    let id1 = FileId(1);
    let mut w1 = BlobFileWriter::create(&vfs, id1).expect("create blob seed 1");
    w1.append_blob(
        BlobKind::Text,
        "hello out-of-row text blob ".repeat(8).as_bytes(),
    )
    .expect("append text blob");
    w1.append_blob(
        BlobKind::Json,
        br#"{"title":"rizzdb","tags":["blob","fuzz"],"count":42}"#,
    )
    .expect("append json blob");
    w1.append_blob(BlobKind::Bytes, &[0x00, 0xFF, 0x10, 0x20, 0xAB, 0xCD])
        .expect("append bytes blob");
    let _ = w1.finish().expect("finish blob seed 1");
    let multi = vfs
        .open_read(&file_name(id1, FileKind::Blob))
        .expect("read blob seed 1")
        .read_all()
        .expect("read_all blob seed 1");

    let id2 = FileId(2);
    let mut w2 = BlobFileWriter::create(&vfs, id2).expect("create blob seed 2");
    w2.append_blob(BlobKind::Text, b"single small blob payload")
        .expect("append small blob");
    let _ = w2.finish().expect("finish blob seed 2");
    let single = vfs
        .open_read(&file_name(id2, FileKind::Blob))
        .expect("read blob seed 2")
        .read_all()
        .expect("read_all blob seed 2");

    vec![("blob_multi_record", multi), ("blob_single_record", single)]
}

/// Fuzzing entrypoint for operator query spill chunks and transaction write-set spill records.
pub fn fuzz_spill_bytes(data: &[u8]) {
    crate::txn::spill::fuzz_spill_bytes_inner(data);
}

/// Builds valid baseline operator and write-set spill corpus seeds.
pub fn seed_corpus_spill() -> Vec<(&'static str, Vec<u8>)> {
    crate::txn::spill::seed_corpus_spill_inner()
}

/// Deterministic `ENUM` fixture used by `fuzz_core_parsers` so `DataType::Enum` and
/// `DataType::Array(ArrayElemType::Enum(_))` exercise live text/binary/coercion/array decoders.
pub fn fuzz_core_enum_def() -> Arc<rizzdb_core::EnumDef> {
    Arc::new(
        rizzdb_core::EnumDef::new(
            rizzdb_core::EnumTypeId::new(1),
            rizzdb_core::ObjectName::in_public("fuzz_mood"),
            &["sad", "ok", "happy", "quoted\"label"],
        )
        .expect("valid fuzz enum fixture"),
    )
}

/// Exhaustive per-`DataType` parser witness exercised by [`fuzz_core_parsers`].
///
/// Covers every `DataType` variant with zero wildcard (`_`) or skip (`continue`) arms; adding a
/// new `DataType` variant fails both compilation and `cargo xtask health --check` until wired here.
fn fuzz_core_type_parsers(
    dt: DataType,
    text: &str,
    payload: &[u8],
    tz: &rizzdb_core::TimeZone,
    enum_lookup: rizzdb_core::ctx::EnumLookup<'_>,
) {
    use rizzdb_core::{
        ArrayVal, Date, Decimal, Interval, IntervalFields, TimeMicros, TimeZone, TimestampMicros,
        array, types,
    };

    if let Ok(val) = dt.parse_pg_text_param_with_enums(text, tz, enum_lookup) {
        assert!(
            dt.admits_param(&val),
            "{dt:?}.parse_pg_text_param_with_enums({text:?}) returned unadmitted param {val:?}"
        );
    }
    let _ = DataType::decode_pg_binary_oid_with_enums(dt.pg_oid(), payload, enum_lookup);
    let _ = DataType::decode_pg_text_oid_with_enums(dt.pg_oid(), text, tz, enum_lookup);

    match dt {
        DataType::Int16 => {
            let _ = DataType::parse_pg_int(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Int32 => {
            let _ = DataType::parse_pg_int(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Int64 => {
            let _ = DataType::parse_pg_int(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Float32 => {
            let _ = DataType::parse_pg_float32(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Float64 => {
            let _ = DataType::parse_pg_float(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Bool => {
            let _ = DataType::parse_pg_bool(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Text => {
            let _ = DataType::Text.parse_value(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Json => {
            let _ = Json::parse(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Decimal { precision, scale } => {
            let _ = Decimal::parse_rounded(text, precision, scale);
            let _ = Decimal::decode_pg_binary(payload);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Date => {
            let _ = Date::parse(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Timestamp => {
            let _ = TimestampMicros::parse(text);
            let _ = TimestampMicros::parse_pg(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Bytes => {
            let _ = DataType::parse_pg_bytea(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Uuid => {
            let _ = types::parse_uuid_bytes(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Timestamptz => {
            let _ = TimestampMicros::parse_pg_tz(text);
            if let Ok(parsed_tz) = TimeZone::parse(text) {
                let _ = TimestampMicros::parse_pg_tz_in("2026-03-08 02:30:00", &parsed_tz);
            }
            let _ = TimestampMicros::parse_pg_tz_in(text, tz);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Interval => {
            let _ = Interval::parse(text);
            let _ = Interval::parse_with_fields(text, Some(IntervalFields::YearToMonth));
            let _ = Interval::parse_with_fields(text, Some(IntervalFields::DayToSecond));
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Time => {
            let _ = TimeMicros::parse(text);
            if let Ok(val) = dt.parse_assignment_value(text) {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
        }
        DataType::Enum(id) => {
            if let Ok(val) = Value::text(text).coerce_for_assignment_with_enums(dt, tz, enum_lookup)
            {
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
            let _ = DataType::decode_pg_binary_oid_with_enums(
                DataType::Enum(id).pg_oid(),
                payload,
                enum_lookup,
            );
        }
        DataType::Array(elem) => {
            if let Ok(arr) = ArrayVal::parse_pg_text_with_enums(elem, text, tz, enum_lookup) {
                let val = Value::Array(arr);
                assert!(dt.admits(&val), "{dt:?} unadmitted {val:?}");
            }
            let _ = array::decode_pg_binary_array_val_with_enums(payload, Some(dt), enum_lookup);
        }
    }
}

/// Fuzzing entrypoint for `rizzdb-core` parsers and wire decoders (`JsonTape`, `Decimal`,
/// temporal/UUID/Time/Interval/TimeZone/Enum parsers, `DataType::decode_pg_{binary,text}_oid*`,
/// `ArrayVal::parse_pg_text*`, `parse_pg_array`, `int2vector`/`oidvector`, and
/// `decode_pg_binary_array*`).
pub fn fuzz_core_parsers(data: &[u8]) {
    use rizzdb_core::{
        ArrayElemType, ArrayVal, Date, Decimal, Interval, IntervalFields, JsonTape, Key,
        MAX_JSON_FLATTEN_DEPTH, MemoryClass, MemoryManager, MemoryShares, ParsedObjectName, RowId,
        TimeMicros, TimeZone, TimestampMicros, array, json_extract_raw, json_extract_text,
        json_flatten_scalars, normalize_json, types, validate_json,
    };

    const MAX_CORE_FUZZ_BYTES: usize = 64 * 1024;
    if data.is_empty() || data.len() > MAX_CORE_FUZZ_BYTES {
        return;
    }

    let enum_def = fuzz_core_enum_def();
    let enum_lookup_fn = |id: rizzdb_core::EnumTypeId| -> Option<Arc<rizzdb_core::EnumDef>> {
        (id == enum_def.id).then(|| Arc::clone(&enum_def))
    };
    let enum_lookup: rizzdb_core::ctx::EnumLookup<'_> = &enum_lookup_fn;
    let tz = match data[0] & 3 {
        0 => TimeZone::Utc,
        1 => TimeZone::parse("America/New_York").expect("valid tz"),
        2 => TimeZone::parse("Asia/Kolkata").expect("valid tz"),
        _ => TimeZone::parse("Pacific/Chatham").expect("valid tz"),
    };

    let mode = data[0] % 7;
    let payload = &data[1..];
    let text_owned;
    let text: &str = match std::str::from_utf8(payload) {
        Ok(s) => s,
        Err(_) => {
            text_owned = String::from_utf8_lossy(payload);
            text_owned.as_ref()
        }
    };

    match mode {
        // 0: JsonTape (unbounded + tight-budget metered parse) & JSON helpers.
        0 => {
            if let Ok(tape) = JsonTape::parse(text) {
                let _ = tape.root();
            }
            let tight =
                MemoryManager::with_shares(4096, MemoryShares::from_budget(4096).with_query(512));
            {
                let _ = JsonTape::parse_with_manager(text, Arc::clone(&tight), MemoryClass::Query);
            }
            debug_assert_eq!(tight.used(MemoryClass::Query), 0);

            if validate_json(text).is_ok() {
                let _ = normalize_json(text);
                if let Ok(j) = Json::parse(text) {
                    let _ = json_flatten_scalars(&j, MAX_JSON_FLATTEN_DEPTH);
                    let _ = json_extract_text(&j, "a");
                    let _ = json_extract_raw(&j, "a");
                }
            }
        }
        // 1: Decimal text and PG binary wire decoding.
        1 => {
            let scale = data.get(1).copied().unwrap_or(0) % 20;
            let prec = (data.get(2).copied().unwrap_or(18) % 38).max(scale.max(1));
            let _ = Decimal::parse(text, scale);
            let _ = Decimal::parse_rounded(text, prec, scale);
            let _ = Decimal::parse_untyped(text);
            let _ = Decimal::parse_untyped_signed(text, true);
            let _ = Decimal::decode_pg_binary(payload);
            if payload.len() > 1 {
                let _ = Decimal::decode_pg_binary(&payload[1..]);
            }
        }
        // 2: Temporal (Date, Time, Timestamp, Timestamptz, TimeZone, Interval) & UUID parsers.
        2 => {
            let _ = Date::parse(text);
            let _ = TimeMicros::parse(text);
            let _ = Interval::parse(text);
            let _ = Interval::parse_with_fields(text, Some(IntervalFields::YearToMonth));
            let _ = Interval::parse_with_fields(text, Some(IntervalFields::DayToSecond));
            let _ = TimestampMicros::parse(text);
            let _ = TimestampMicros::parse_pg(text);
            let _ = TimestampMicros::parse_pg_tz(text);
            if let Ok(parsed_tz) = TimeZone::parse(text) {
                let _ = TimestampMicros::parse_pg_tz_in("2026-11-01 01:30:00", &parsed_tz);
            }
            let _ = TimestampMicros::parse_pg_tz_in(text, &tz);
            let _ = types::parse_uuid_bytes(text);
            let _ = DataType::decode_pg_binary_oid(1082, payload); // date
            let _ = DataType::decode_pg_binary_oid(1083, payload); // time
            let _ = DataType::decode_pg_binary_oid(1114, payload); // timestamp
            let _ = DataType::decode_pg_binary_oid(1184, payload); // timestamptz
            let _ = DataType::decode_pg_binary_oid(1186, payload); // interval
            let _ = DataType::decode_pg_binary_oid(2950, payload); // uuid
        }
        // 3: PG array text, int2vector/oidvector, ArrayVal::parse_pg_text_with_enums, binary arrays.
        3 => {
            let _ = array::parse_pg_array(text);
            let _ = array::parse_pg_int2vector(text);
            let _ = array::parse_pg_oidvector(text);
            let idx = payload.first().copied().unwrap_or(0) as usize;
            let elem = ArrayElemType::SAMPLE_VARIANTS[idx % ArrayElemType::SAMPLE_VARIANTS.len()];
            let sub_text = if payload.len() > 1 {
                std::str::from_utf8(&payload[1..]).unwrap_or(text)
            } else {
                text
            };
            let _ = ArrayVal::parse_pg_text_with_enums(elem, text, &tz, enum_lookup);
            let _ = ArrayVal::parse_pg_text_with_enums(elem, sub_text, &tz, enum_lookup);
            let _ = ArrayVal::parse_pg_text_with_enums(
                ArrayElemType::Enum(enum_def.id),
                text,
                &tz,
                enum_lookup,
            );
            let _ = array::decode_pg_binary_array(payload, None);
            let _ = array::decode_pg_binary_array_val_with_enums(payload, None, enum_lookup);
            let _ = array::decode_pg_binary_array_val_with_enums(
                payload,
                Some(elem.to_data_type()),
                enum_lookup,
            );
        }
        // 4: PG binary & text OID dispatchers derived dynamically from all sample DataTypes.
        4 => {
            if payload.len() >= 4 {
                let raw_oid = i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let body = &payload[4..];
                let _ = DataType::decode_pg_binary_oid_with_enums(raw_oid, body, enum_lookup);
                if let Ok(s) = std::str::from_utf8(body) {
                    let _ = DataType::decode_pg_text_oid_with_enums(raw_oid, s, &tz, enum_lookup);
                }
            }
            let mut pg_oids: Vec<i32> = DataType::all_sample_data_types()
                .into_iter()
                .map(DataType::pg_oid)
                .collect();
            pg_oids.extend_from_slice(&[22, 26, 30, 1043, 1187]);
            let sel = payload.first().copied().unwrap_or(0) as usize;
            let oid = pg_oids[sel % pg_oids.len()];
            let rest = payload.get(1..).unwrap_or(&[]);
            let _ = DataType::decode_pg_binary_oid_with_enums(oid, rest, enum_lookup);
            if let Ok(s) = std::str::from_utf8(rest) {
                let _ = DataType::decode_pg_text_oid_with_enums(oid, s, &tz, enum_lookup);
            }
        }
        // 5: Exhaustive per-DataType parser sweep (zero skips) + qualified identifier splitting.
        5 => {
            for dt in DataType::all_sample_data_types() {
                fuzz_core_type_parsers(dt, text, payload, &tz, enum_lookup);
            }
            let _ = ParsedObjectName::parse_sql_ident(text);
        }
        // 6: Ordered-index key codec fuzzing over every ordered-index DataType (canonical
        // round-trip and lossless Interval/Interval[] trailer decoding).
        _ => {
            let ordered_types: Vec<DataType> = DataType::all_sample_data_types()
                .into_iter()
                .filter(|dt| dt.is_ordered_index_type())
                .collect();
            let b0 = payload.first().copied().unwrap_or(0);
            let b1 = payload.get(1).copied().unwrap_or(0);
            let col = rizzdb_core::IndexColumn {
                data_type: ordered_types[(b0 as usize) % ordered_types.len()],
                nullable: (b1 & 1) != 0,
                desc: (b1 & 2) != 0,
            };
            let cols = [col];
            let raw = payload.get(2..).unwrap_or(&[]);
            let key = Key::from_bytes(raw);
            if let Some((tuple, row)) = key.decode_index(&cols) {
                let re = Key::encode_index(&cols, &tuple, row).expect("decoded key must re-encode");
                assert_eq!(re, key, "non-canonical decode_index for {col:?}");
            }
            let _ = key.decode_index_prefix(&cols);
            let _ = key.index_sort_prefix(&cols);
            let seed = raw.iter().fold(0u64, |acc, &b| {
                acc.wrapping_mul(131).wrapping_add(u64::from(b))
            });
            let sample = col.data_type.sample_admitted_value_from_seed(seed);
            let enc = Key::encode_index(&cols, std::slice::from_ref(&sample), RowId::new(seed))
                .expect("sample admitted value must encode");
            let (dec, row) = enc
                .decode_index(&cols)
                .expect("encoded ordered-index key must decode");
            assert_eq!(row, RowId::new(seed));
            assert!(
                dec[0].identical_index_repr(&sample),
                "lossless round-trip failed for {col:?}: got {:?}, want {:?}",
                dec[0],
                sample
            );
        }
    }
}

/// Builds valid baseline seed corpus for `core_parsers` covering every parser mode and `DataType`.
pub fn seed_corpus_core_parsers() -> Vec<(&'static str, Vec<u8>)> {
    let mut seeds: Vec<(&'static str, Vec<u8>)> = Vec::new();

    // Mode 0 (tag 0): JSON documents (nested, escaped unicode, arrays, numbers).
    let mut j1 = vec![0u8];
    j1.extend_from_slice(br#"{"a":[1,true,null,"hi\u0020there",{"b":-3.14e2}]}"#);
    seeds.push(("json_nested", j1));

    let mut j2 = vec![0u8];
    j2.extend_from_slice(br#"{"k":"\"escaped\\slash\n\t\r","n":18446744073709551615}"#);
    seeds.push(("json_escapes", j2));

    // Mode 1 (tag 1): Decimal text + PG binary numeric (123.45: ndigits=2, weight=0, sign=0, dscale=2, digits=[123,4500]).
    let mut d1 = vec![1u8];
    d1.extend_from_slice(b"-1234567890.012345");
    seeds.push(("decimal_text", d1));

    let mut d2 = vec![1u8];
    d2.extend_from_slice(&[
        0x00, 0x02, // ndigits = 2
        0x00, 0x00, // weight = 0
        0x00, 0x00, // sign = NUMERIC_POS
        0x00, 0x02, // dscale = 2
        0x00, 0x7B, // 123
        0x11, 0x94, // 4500
    ]);
    seeds.push(("decimal_pg_binary", d2));

    // Mode 2 (tag 2): Temporal (TimestampTz, Time, Interval, TimeZone) + UUID.
    let mut t1 = vec![2u8];
    t1.extend_from_slice(b"2026-12-25 23:59:59.123456+02:00");
    seeds.push(("timestamp_tz", t1));

    let mut t2 = vec![2u8];
    t2.extend_from_slice(b"550e8400-e29b-41d4-a716-446655440000");
    seeds.push(("uuid_text", t2));

    let mut t3 = vec![2u8];
    t3.extend_from_slice(b"23:59:59.123456");
    seeds.push(("time_text", t3));

    let mut t4 = vec![2u8];
    t4.extend_from_slice(b"1 year 2 mons 3 days 04:05:06.789012");
    seeds.push(("interval_text", t4));

    let mut t5 = vec![2u8];
    t5.extend_from_slice(b"America/New_York");
    seeds.push(("timezone_name", t5));

    // Mode 3 (tag 3): PG text array, quoted/NULL elements, enum array, and PG binary int4[].
    let mut a1 = vec![3u8];
    a1.extend_from_slice(br#"{1,2,NULL,-42}"#);
    seeds.push(("array_text_int", a1));

    let mut a2 = vec![3u8];
    a2.extend_from_slice(br#"{"hello, \"world\"",NULL,"","a\\b"}"#);
    seeds.push(("array_text_quoted", a2));

    let mut a3 = vec![3u8];
    // PG binary int4[] = [10, NULL, 20]: ndim=1, has_null=1, elem_oid=23, dim=3, lb=1
    a3.extend_from_slice(&1i32.to_be_bytes());
    a3.extend_from_slice(&1i32.to_be_bytes());
    a3.extend_from_slice(&23i32.to_be_bytes());
    a3.extend_from_slice(&3i32.to_be_bytes());
    a3.extend_from_slice(&1i32.to_be_bytes());
    a3.extend_from_slice(&4i32.to_be_bytes());
    a3.extend_from_slice(&10i32.to_be_bytes());
    a3.extend_from_slice(&(-1i32).to_be_bytes());
    a3.extend_from_slice(&4i32.to_be_bytes());
    a3.extend_from_slice(&20i32.to_be_bytes());
    seeds.push(("array_pg_binary_int4", a3));

    let mut a4 = vec![3u8];
    a4.extend_from_slice(br#"{sad,ok,NULL,"quoted\"label"}"#);
    seeds.push(("array_text_enum", a4));

    // Mode 4 (tag 4): PG binary OID payloads (int8 OID=20, uuid OID=2950, time OID=1083, interval OID=1186, enum OID=200002).
    let mut b1 = vec![4u8];
    b1.extend_from_slice(&20i32.to_be_bytes());
    b1.extend_from_slice(&42i64.to_be_bytes());
    seeds.push(("pg_binary_int8", b1));

    let mut b2 = vec![4u8];
    b2.extend_from_slice(&2950i32.to_be_bytes());
    b2.extend_from_slice(&[
        0x55, 0x0e, 0x84, 0x00, 0xe2, 0x9b, 0x41, 0xd4, 0xa7, 0x16, 0x44, 0x66, 0x55, 0x44, 0x00,
        0x00,
    ]);
    seeds.push(("pg_binary_uuid", b2));

    let mut b3 = vec![4u8];
    b3.extend_from_slice(&1083i32.to_be_bytes());
    b3.extend_from_slice(&(12i64 * 3_600 * 1_000_000 + 345_678).to_be_bytes());
    seeds.push(("pg_binary_time", b3));

    let mut b4 = vec![4u8];
    b4.extend_from_slice(&1186i32.to_be_bytes());
    b4.extend_from_slice(&(3_600_000_000i64).to_be_bytes()); // micros
    b4.extend_from_slice(&3i32.to_be_bytes()); // days
    b4.extend_from_slice(&14i32.to_be_bytes()); // months
    seeds.push(("pg_binary_interval", b4));

    let mut b5 = vec![4u8];
    b5.extend_from_slice(
        &DataType::Enum(rizzdb_core::EnumTypeId::new(1))
            .pg_oid()
            .to_be_bytes(),
    );
    b5.extend_from_slice(b"happy");
    seeds.push(("pg_binary_enum", b5));

    // Mode 5 (tag 5): Scalar PG text / bytea / enum label / qualified identifier.
    let mut v1 = vec![5u8];
    v1.extend_from_slice(br"\xdeadbeef00ff");
    seeds.push(("pg_bytea_hex", v1));

    let mut v2 = vec![5u8];
    v2.extend_from_slice(br#""my""schema"."my.table""#);
    seeds.push(("qualified_ident", v2));

    let mut v3 = vec![5u8];
    v3.extend_from_slice(b"happy");
    seeds.push(("enum_label_text", v3));

    // Mode 6 (tag 6): Ordered-index key codec over Interval/Enum/Time.
    let mut k1 = vec![6u8, 14, 0];
    k1.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
    seeds.push(("ordered_index_key", k1));

    seeds
}
