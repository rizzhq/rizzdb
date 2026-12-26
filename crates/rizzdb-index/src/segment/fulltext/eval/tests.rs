use std::sync::Arc;

use rizzdb_core::ctx::Unmetered;
use rizzdb_core::{ColumnId, IndexId, TableId, Timestamp};
use rizzdb_log::SimVfs;
use rizzdb_log::files::FileId;

use crate::fts::{FtsInsertScratch, PreparedFtsDoc};
use crate::segment::cache::NoopSegmentCache;

use super::*;
use crate::segment::fulltext::{
    FtsBulkBuilder64, FtsRowChange, FtsSegmentExpect, FtsSegmentReader, flush_fts_delta_to_segment,
    merge_fts_segments, write_fts_shards_to_segment,
};

#[test]
fn fts_segments_parity_across_layers_and_64bit_row_ids() {
    let vfs = SimVfs::new(0xF75_0001);
    let idx = IndexId::new(1);
    let tbl = TableId::new(1);
    let cols = vec![ColumnId::new(1), ColumnId::new(2)];
    let cache: Arc<dyn crate::segment::cache::SegmentCache> =
        Arc::new(NoopSegmentCache::unlimited());
    let res = Unmetered { micros: 0 };

    // 1. Build a corpus in BOTH an in-memory `FtsDelta` and `FtsBulkBuilder64` -> base `.seg`.
    let corpus = [
        (
            0u64,
            "Quantum Photonics Laptop",
            "oled display usb-c battery life",
        ),
        (
            1,
            "Quantum Computing Guide",
            "quantum quantum quantum physics handbook",
        ),
        (
            2,
            "Wireless Mechanical Keyboard",
            "wi-fi 7 bluetooth mechanical switches",
        ),
        (
            3,
            "Ultra OLED Monitor",
            "4k oled monitor hdr color accuracy",
        ),
        (
            4,
            "Quantum Mechanics Intro",
            "quantum lattice photonics experiments",
        ),
        (
            5,
            "Studio Headphones Pro",
            "noise cancelling studio monitor headphones",
        ),
    ];
    let mut ref_delta = FtsDelta::empty();
    let mut ref_scratch = FtsInsertScratch::default();
    let mut bulk = FtsBulkBuilder64::new();
    for &(id, title, body) in &corpus {
        ref_delta.apply_row_change(
            Timestamp::new(1),
            &FtsRowChange {
                row_id: id,
                old_doc_len: None,
                new_doc: Some(PreparedFtsDoc::from_text(title, body, &mut ref_scratch)),
            },
        );
        bulk.add_doc(id, title, body);
    }
    let ref_snap = FtsSnapshot {
        index: idx,
        table: tbl,
        columns: cols.clone(),
        base: None,
        deltas: Vec::new(),
        frozen: Vec::new(),
        active: ref_delta,
        lower: Timestamp::new(1),
        upper: Timestamp::new(1),
    };
    let shard = bulk.into_sorted_shard();
    let base_ref = write_fts_shards_to_segment(
        &vfs,
        FileId(1),
        idx,
        tbl,
        &cols,
        vec![shard],
        true,
        Timestamp::new(1),
    )
    .unwrap();
    let base_reader = Arc::new(
        FtsSegmentReader::open(
            &vfs,
            &base_ref,
            &FtsSegmentExpect {
                index: idx,
                table: tbl,
                columns: cols.clone(),
                is_base: true,
            },
            Arc::clone(&cache),
        )
        .unwrap(),
    );

    let snap = FtsSnapshot {
        index: idx,
        table: tbl,
        columns: cols.clone(),
        base: Some(Arc::clone(&base_reader)),
        deltas: Vec::new(),
        frozen: Vec::new(),
        active: FtsDelta::empty(),
        lower: Timestamp::new(1),
        upper: Timestamp::new(1),
    };

    // Verify bit-identical BM25 scores across single-term, multi-term, prefix, typo, phrase!
    for q in [
        "quantum",
        "quantum photonics",
        "wifi",
        "quantu*",
        "quantm", // typo edit-distance 1
        "\"oled monitor\"",
        "\"quantum lattice\"",
        "\"oled display\"",
    ] {
        let l_res = ref_snap.search(q, None, 10, &res).unwrap();
        let s_res = snap.search(q, None, 10, &res).unwrap();
        assert_eq!(s_res.total_hits, l_res.total_hits, "query={q}");
        assert!(s_res.total_hits > 0, "expected hits for query={q}");
        assert_eq!(
            s_res.used_typo_fallback, l_res.used_typo_fallback,
            "query={q}"
        );
        let l_top: Vec<(u64, u32)> = l_res
            .top_docs
            .iter()
            .map(|&(d, s)| (d, s.to_bits()))
            .collect();
        let s_top: Vec<(u64, u32)> = s_res
            .top_docs
            .iter()
            .map(|&(d, s)| (d, s.to_bits()))
            .collect();
        assert_eq!(s_top, l_top, "bit-identical BM25 ranking for query={q}");
    }

    // 2. Apply updates, deletes, and native 64-bit RowId (> u32::MAX) inserts into delta `.seg`
    //    and merge into a new base `.seg`.
    let high_id = u64::from(u32::MAX) + 777;
    let mut scratch = FtsInsertScratch::default();
    let mut delta = FtsDelta::empty();
    // Update doc 1 (remove quantum, make it keyboard).
    let old1_dl = PreparedFtsDoc::doc_len_of_text(corpus[1].1, corpus[1].2, &mut scratch);
    delta.apply_row_change(
        Timestamp::new(2),
        &FtsRowChange {
            row_id: 1,
            old_doc_len: Some(old1_dl),
            new_doc: Some(PreparedFtsDoc::from_text(
                "Ergonomic Keyboard",
                "mechanical switches",
                &mut scratch,
            )),
        },
    );
    // Delete doc 0.
    let old0_dl = PreparedFtsDoc::doc_len_of_text(corpus[0].1, corpus[0].2, &mut scratch);
    delta.apply_row_change(
        Timestamp::new(2),
        &FtsRowChange {
            row_id: 0,
            old_doc_len: Some(old0_dl),
            new_doc: None,
        },
    );
    // Insert 64-bit doc (`> u32::MAX`).
    delta.apply_row_change(
        Timestamp::new(3),
        &FtsRowChange {
            row_id: high_id,
            old_doc_len: None,
            new_doc: Some(PreparedFtsDoc::from_text(
                "Quantum Photonics Supercomputer",
                "quantum quantum photonics cluster",
                &mut scratch,
            )),
        },
    );

    let d_ref = flush_fts_delta_to_segment(
        &vfs,
        FileId(2),
        idx,
        tbl,
        &cols,
        &delta,
        false,
        Timestamp::new(1),
        Timestamp::new(1),
    )
    .unwrap();
    let d_reader = Arc::new(
        FtsSegmentReader::open(
            &vfs,
            &d_ref,
            &FtsSegmentExpect {
                index: idx,
                table: tbl,
                columns: cols.clone(),
                is_base: false,
            },
            Arc::clone(&cache),
        )
        .unwrap(),
    );

    let snap_multi = FtsSnapshot {
        index: idx,
        table: tbl,
        columns: cols.clone(),
        base: Some(Arc::clone(&base_reader)),
        deltas: vec![Arc::clone(&d_reader)],
        frozen: Vec::new(),
        active: FtsDelta::empty(),
        lower: Timestamp::new(1),
        upper: Timestamp::new(3),
    };
    assert_eq!(snap_multi.doc_count(), 6); // 6 - 1 deleted + 1 inserted
    let q_multi = snap_multi
        .search("quantum photonics", None, 10, &res)
        .unwrap();
    assert_eq!(q_multi.total_hits, 2); // doc 4 and high_id (doc 0 was deleted!)
    assert_eq!(q_multi.top_docs[0].0, high_id);
    assert!(q_multi.matched.contains(high_id));
    assert!(!q_multi.matched.contains(0));

    // 3. Merge base + delta into new base `.seg` and verify identical results.
    let merged_ref = merge_fts_segments(
        &vfs,
        FileId(3),
        idx,
        tbl,
        &cols,
        Some(base_reader.as_ref()),
        &[d_reader],
        true,
        Timestamp::new(3),
    )
    .unwrap();
    let merged_reader = Arc::new(
        FtsSegmentReader::open(
            &vfs,
            &merged_ref,
            &FtsSegmentExpect {
                index: idx,
                table: tbl,
                columns: cols.clone(),
                is_base: true,
            },
            Arc::clone(&cache),
        )
        .unwrap(),
    );
    let snap_merged = FtsSnapshot {
        index: idx,
        table: tbl,
        columns: cols,
        base: Some(merged_reader),
        deltas: Vec::new(),
        frozen: Vec::new(),
        active: FtsDelta::empty(),
        lower: Timestamp::new(3),
        upper: Timestamp::new(3),
    };
    assert_eq!(snap_merged.doc_count(), snap_multi.doc_count());
    assert_eq!(snap_merged.total_doc_len(), snap_multi.total_doc_len());
    let q_merged = snap_merged
        .search("quantum photonics", None, 10, &res)
        .unwrap();
    assert_eq!(q_merged.total_hits, q_multi.total_hits);
    assert_eq!(q_merged.top_docs, q_multi.top_docs);
    assert_eq!(q_merged.matched, q_multi.matched);
}
