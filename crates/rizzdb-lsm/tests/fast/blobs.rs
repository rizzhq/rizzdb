//! Out-of-row blob references in LSM runs, zero-`.blb`-read compaction, and `BlobMixed` column
//! scans (`ADR-0089`).

#![allow(clippy::unwrap_used)]

use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rizzdb_core::{
    BlobKind, BlobReader, BlobRef, ColumnDef, ColumnId, DataType, Json, Result, Row, TableDef,
    TableId, Timestamp, Value, ValueRange,
};
use rizzdb_log::SimVfs;
use rizzdb_log::blob::BlobFileWriter;
use rizzdb_log::files::FileId;
use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
use rizzdb_lsm::colscan::{ColumnChunks, ColumnScanInput, ColumnScanStats, LsmColumnScan};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::{
    Compaction, CompactionConfig, CompactionKind, LEVELS, Levels, Origin, Picker, RunCursor,
    RunHandle, RunOptions, RunValue, RunWriter, Seek, Tree, Version,
};

const TABLE: TableId = TableId::new(41);

struct CountingBlobReader {
    vfs: Arc<SimVfs>,
    reads: AtomicUsize,
}

impl CountingBlobReader {
    fn new(vfs: Arc<SimVfs>) -> Self {
        Self {
            vfs,
            reads: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn reset(&self) {
        self.reads.store(0, Ordering::SeqCst);
    }
}

impl BlobReader for CountingBlobReader {
    fn read_blob(&self, kind: BlobKind, bref: BlobRef) -> Result<Value> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        rizzdb_log::blob::read_blob_metered(
            self.vfs.as_ref(),
            kind,
            bref,
            &rizzdb_core::MemoryManager::unlimited(),
        )
    }
}

fn table_def() -> TableDef {
    TableDef {
        id: TABLE,
        name: rizzdb_core::ObjectName::in_public("blob_items"),
        columns: vec![
            ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "body".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
            ColumnDef {
                name: "payload".to_owned(),
                data_type: DataType::Bytes,
                nullable: true,
            },
            ColumnDef {
                name: "doc".to_owned(),
                data_type: DataType::Json,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::new(0)],
        primary_key_index: Some(rizzdb_core::IndexId::ZERO),
        storage: rizzdb_core::TableStorage::Column,
        evolution: rizzdb_core::Evolution::default(),
        constraints: rizzdb_core::TableConstraints::default(),
    }
}

fn col_format() -> BlockFormat {
    BlockFormat::Columns(Arc::from([
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: false,
        },
        ColumnSpec {
            data_type: DataType::Text,
            nullable: true,
        },
        ColumnSpec {
            data_type: DataType::Bytes,
            nullable: true,
        },
        ColumnSpec {
            data_type: DataType::Json,
            nullable: true,
        },
    ]))
}

#[test]
fn blob_mixed_column_run_roundtrip_zero_read_compaction_and_unprojected_scan() {
    let vfs = Arc::new(SimVfs::new(4101));

    // Write two `.blb` files: blob file 100 holds initial values (overwritten at ts=2 so it
    // becomes dead during compaction); blob file 101 holds the replacement value.
    let mut bw1 = BlobFileWriter::create(vfs.as_ref(), FileId(100)).unwrap();
    let big_text_0 = "alpha-".repeat(1200);
    let big_bytes_0 = vec![0xABu8; 6_000];
    let big_json_0 = format!("{{\"k\":\"{}\"}}", "j".repeat(5_000));
    let ref_text_0 = bw1
        .append_blob(BlobKind::Text, big_text_0.as_bytes())
        .unwrap();
    let ref_bytes_0 = bw1.append_blob(BlobKind::Bytes, &big_bytes_0).unwrap();
    let ref_json_0 = bw1
        .append_blob(BlobKind::Json, big_json_0.as_bytes())
        .unwrap();
    bw1.finish().unwrap();

    let mut bw2 = BlobFileWriter::create(vfs.as_ref(), FileId(101)).unwrap();
    let big_text_2 = "beta-".repeat(1500);
    let ref_text_2 = bw2
        .append_blob(BlobKind::Text, big_text_2.as_bytes())
        .unwrap();
    bw2.finish().unwrap();

    let opts = RunOptions {
        block_bytes: 4096,
        origin: Origin::Flush,
        format: col_format(),
        ..RunOptions::default()
    };

    // Older run (file 10): row 0 (3 blobs in file 100), row 1 (inline values), row 2 (nulls).
    let mut w1 =
        RunWriter::new(vfs.as_ref(), FileId(10), Tree::Rows, TABLE, 4, opts.clone()).unwrap();
    let row0_v1 = Row::with_blobs(
        vec![Value::Int64(0), Value::Null, Value::Null, Value::Null],
        vec![
            (1, BlobKind::Text, ref_text_0),
            (2, BlobKind::Bytes, ref_bytes_0),
            (3, BlobKind::Json, ref_json_0),
        ],
    );
    let row1_v1 = Row::new(vec![
        Value::Int64(1),
        Value::text("small-inline"),
        Value::bytes(b"tiny".as_slice()),
        Value::Json(Json::parse("{\"x\":1}").unwrap()),
    ]);
    let row2_v1 = Row::new(vec![Value::Int64(2), Value::Null, Value::Null, Value::Null]);
    w1.push_value(
        &row_key(0),
        Timestamp::new(1),
        Some(&RunValue::Row(row0_v1)),
    )
    .unwrap();
    w1.push_value(
        &row_key(1),
        Timestamp::new(1),
        Some(&RunValue::Row(row1_v1)),
    )
    .unwrap();
    w1.push_value(
        &row_key(2),
        Timestamp::new(1),
        Some(&RunValue::Row(row2_v1)),
    )
    .unwrap();
    let run1_ref = w1.finish().unwrap();
    let run1 = Arc::new(
        RunHandle::open_format(vfs.as_ref(), &run1_ref, Tree::Rows, TABLE, &col_format()).unwrap(),
    );
    assert_eq!(run1.blob_ids(), &[100]);

    // Newer run (file 11): overwrite row 0 with blob in file 101 so file 100 becomes dead at
    // horizon >= 2.
    let mut w2 =
        RunWriter::new(vfs.as_ref(), FileId(11), Tree::Rows, TABLE, 4, opts.clone()).unwrap();
    let row0_v2 = Row::with_blobs(
        vec![
            Value::Int64(0),
            Value::Null,
            Value::bytes(b"now-inline".as_slice()),
            Value::Null,
        ],
        vec![(1, BlobKind::Text, ref_text_2)],
    );
    w2.push_value(
        &row_key(0),
        Timestamp::new(2),
        Some(&RunValue::Row(row0_v2)),
    )
    .unwrap();
    let run2_ref = w2.finish().unwrap();
    let run2 = Arc::new(
        RunHandle::open_format(vfs.as_ref(), &run2_ref, Tree::Rows, TABLE, &col_format()).unwrap(),
    );
    assert_eq!(run2.blob_ids(), &[101]);

    // Place run2 at L0 and run1 at L1, then compact L0 -> L1 at horizon = 2. Compaction has no
    // `BlobReader` and must NOT read any `.blb` file, dropping file 100 and keeping file 101.
    let mut vecs: Vec<Vec<Arc<RunHandle>>> = vec![Vec::new(); LEVELS];
    vecs[0].push(Arc::clone(&run2));
    vecs[1].push(Arc::clone(&run1));
    let levels = Levels::new(Tree::Rows, TABLE, vecs).unwrap();
    let comp_cfg = CompactionConfig {
        l0_trigger: 1,
        l0_overlap_ratio: 1000,
        ..CompactionConfig::default()
    };
    let plan = Picker::new()
        .pick(&levels, Timestamp::new(2), &comp_cfg)
        .expect("L0 -> L1 compaction plan");
    assert_eq!(plan.kind, CompactionKind::Merge);
    let mut next_id = 20u64;
    let mut comp =
        Compaction::new(plan, &comp_cfg).with_format(col_format(), [opts.group_bounds(); 2]);
    while !comp.is_done() {
        comp.step(vfs.as_ref(), &mut || {
            let id = FileId(next_id);
            next_id += 1;
            Ok(id)
        })
        .unwrap();
    }
    let out = comp.finish();
    assert_eq!(out.edit.added.len(), 1);
    let reader = Arc::new(CountingBlobReader::new(Arc::clone(&vfs)));
    let compacted = Arc::new(
        RunHandle::open_format(
            vfs.as_ref(),
            &out.edit.added[0],
            Tree::Rows,
            TABLE,
            &col_format(),
        )
        .unwrap()
        .with_blobs(Arc::clone(&reader) as Arc<dyn BlobReader>),
    );
    assert_eq!(
        compacted.blob_ids(),
        &[101],
        "compaction drops obsolete blob file 100 and retains live blob file 101"
    );

    // Cursor read of the compacted run returns the preserved BlobRef without reading `.blb`.
    let cursor = RunCursor::seek_isolated(Arc::clone(&compacted), Seek::First).unwrap();
    let entry = cursor.entry().unwrap();
    let Some(RunValue::Row(r0)) = entry.value() else {
        panic!("expected row");
    };
    assert_eq!(r0.blob_at(1), Some((BlobKind::Text, ref_text_2)));
    assert_eq!(r0.values()[2], Value::bytes(b"now-inline".as_slice()));
    assert_eq!(
        reader.count(),
        0,
        "RunCursor reading compacted row must not touch .blb"
    );

    // Column scan tests with the CountingBlobReader:
    let def = table_def();
    let mut level_vecs: Vec<Vec<Arc<RunHandle>>> = vec![Vec::new(); LEVELS];
    level_vecs[1].push(Arc::clone(&compacted));
    let row_levels = Levels::new(Tree::Rows, TABLE, level_vecs).unwrap();
    let version = Arc::new(Version::from_trees(vec![row_levels]));

    // 1. Unprojected scan (`id` only): ZERO `.blb` reads!
    reader.reset();
    let mut scan = LsmColumnScan::new(
        ColumnScanInput::new(Arc::clone(&version), |v| (Vec::new(), Arc::clone(v)))
            .with_blobs(Arc::clone(&reader) as Arc<dyn BlobReader>),
        Timestamp::new(2),
        &col_format(),
        &def,
        &[0],
        Vec::new(),
        Box::new(|_: ColumnScanStats| {}),
    )
    .unwrap();
    let mut ids = Vec::new();
    loop {
        let chunk = scan.next_chunk(64).unwrap();
        for i in 0..chunk.batch.row_ids.len() {
            ids.push(chunk.batch.columns[0].get(i));
        }
        if !chunk.more {
            break;
        }
    }
    assert_eq!(ids, vec![Value::Int64(0), Value::Int64(1), Value::Int64(2)]);
    assert_eq!(
        reader.count(),
        0,
        "unprojected scan must perform zero .blb reads"
    );

    // 2. Filtered scan (`id = 1`, projecting `body`): row 1 is inline, row 0 (blob) is filtered
    //    out -> ZERO `.blb` reads!
    reader.reset();
    let mut scan = LsmColumnScan::new(
        ColumnScanInput::new(Arc::clone(&version), |v| (Vec::new(), Arc::clone(v)))
            .with_blobs(Arc::clone(&reader) as Arc<dyn BlobReader>),
        Timestamp::new(2),
        &col_format(),
        &def,
        &[0, 1],
        vec![(
            0,
            ValueRange {
                column: ColumnId::new(0),
                lower: Bound::Included(Value::Int64(1)),
                upper: Bound::Included(Value::Int64(1)),
            },
        )],
        Box::new(|_: ColumnScanStats| {}),
    )
    .unwrap();
    let mut got = Vec::new();
    loop {
        let chunk = scan.next_chunk(64).unwrap();
        for i in 0..chunk.batch.row_ids.len() {
            got.push((chunk.batch.columns[0].get(i), chunk.batch.columns[1].get(i)));
        }
        if !chunk.more {
            break;
        }
    }
    assert_eq!(got, vec![(Value::Int64(1), Value::text("small-inline"))]);
    assert_eq!(
        reader.count(),
        0,
        "filtered scan must not read .blb for non-surviving rows"
    );

    // 3. Filtered scan (`id = 0`, projecting `body`): reads `.blb` ONCE for surviving row 0.
    reader.reset();
    let mut scan = LsmColumnScan::new(
        ColumnScanInput::new(Arc::clone(&version), |v| (Vec::new(), Arc::clone(v)))
            .with_blobs(Arc::clone(&reader) as Arc<dyn BlobReader>),
        Timestamp::new(2),
        &col_format(),
        &def,
        &[0, 1],
        vec![(
            0,
            ValueRange {
                column: ColumnId::new(0),
                lower: Bound::Included(Value::Int64(0)),
                upper: Bound::Included(Value::Int64(0)),
            },
        )],
        Box::new(|_: ColumnScanStats| {}),
    )
    .unwrap();
    let mut got = Vec::new();
    loop {
        let chunk = scan.next_chunk(64).unwrap();
        for i in 0..chunk.batch.row_ids.len() {
            got.push((chunk.batch.columns[0].get(i), chunk.batch.columns[1].get(i)));
        }
        if !chunk.more {
            break;
        }
    }
    assert_eq!(got, vec![(Value::Int64(0), Value::text(&big_text_2))]);
    assert_eq!(
        reader.count(),
        1,
        "filtered scan must read .blb once for the single surviving row"
    );
}
