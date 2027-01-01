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

/// Multi-block (`> 2 * DOC_LEN_BLOCK_DOCS`, spanning 2 Dense + 1 Sparse `DocLenBlock`s) brute-force
/// BM25 oracle verifying both `DocLenVisitor` implementations (`MonotoneVisitor` and
/// `MultiTermVisitor`) across single-term, multi-term, title-boost, `skip_extra`, `within` filter,
/// and exact tie-boundary (`include_ties = false` and `true`) queries.
#[test]
fn wand_doc_len_visitor_multi_block_brute_force_oracle() {
    use super::super::DOC_LEN_BLOCK_DOCS;

    let vfs = SimVfs::new(0xF75_A10C);
    let idx = IndexId::new(11);
    let tbl = TableId::new(7);
    let cols = vec![ColumnId::new(1), ColumnId::new(2)];
    let cache: Arc<dyn crate::segment::cache::SegmentCache> =
        Arc::new(NoopSegmentCache::unlimited());
    let res = Unmetered { micros: 0 };

    // Build 9,216 docs across 3 DocLenBlocks:
    // - Block 0 (Dense):  doc_ids 0..4_096
    // - Block 1 (Dense):  doc_ids 4_096..8_192
    // - Block 2 (Sparse): doc_ids 200_000 + i * 250 for i in 0..1_024
    let mut bulk = FtsBulkBuilder64::new();
    let mut scratch = FtsInsertScratch::default();
    // Oracle state per doc: (doc_id, doc_len, term -> (tf_all, tf_title)).
    let mut doc_meta: Vec<(u64, u16)> = Vec::with_capacity(DOC_LEN_BLOCK_DOCS * 2 + 1_024);
    let mut term_postings: FxMap<&'static str, Vec<(u64, u32, u32)>> = FxMap::new();

    let filler_words = ["pad", "noise", "extra", "alpha", "beta", "gamma", "delta"];
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next_u64 = || {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        rng
    };

    let total_docs = DOC_LEN_BLOCK_DOCS * 2 + 1_024;
    let mut title = String::new();
    let mut body = String::new();
    for i in 0..total_docs {
        let doc_id = if i < DOC_LEN_BLOCK_DOCS * 2 {
            i as u64
        } else {
            200_000 + ((i - DOC_LEN_BLOCK_DOCS * 2) as u64) * 250
        };
        title.clear();
        body.clear();

        // Inject deliberate cross-block ties at 3 specific offsets in every block so exact-floor
        // tie-break pruning in `MonotoneVisitor` and `MultiTermVisitor` is stressed.
        let is_tie_doc = i == 10
            || i == 150
            || i == DOC_LEN_BLOCK_DOCS + 10
            || i == DOC_LEN_BLOCK_DOCS + 150
            || i == DOC_LEN_BLOCK_DOCS * 2 + 10
            || i == DOC_LEN_BLOCK_DOCS * 2 + 150;

        if is_tie_doc {
            title.push_str("tiepure tiemulti");
            body.push_str("tiepure tiemulti tiesolo common");
        } else {
            let r = next_u64();
            // Pure tf=1 term ("solo") across all 3 blocks (triggers MonotoneVisitor with empty skip_extra).
            if r % 3 == 0 {
                body.push_str("solo ");
            }
            // Title-only term ("headline") so all_bm == title_bm (triggers MultiTermVisitor exact_title_same).
            if (r >> 2) % 7 == 0 {
                title.push_str("headline ");
            }
            // Mixed tf=1 / tf>1 term ("rust") with occasional title boost (triggers MonotoneVisitor + skip_extra).
            if (r >> 4) % 4 == 0 {
                if (r >> 8) % 5 == 0 {
                    title.push_str("rust ");
                }
                let reps = if (r >> 12) % 7 == 0 { 3 } else { 1 };
                for _ in 0..reps {
                    body.push_str("rust ");
                }
            }
            // Second term ("engine") for multi-term queries (triggers MultiTermVisitor).
            if (r >> 16) % 5 == 0 {
                if (r >> 20) % 4 == 0 {
                    title.push_str("engine ");
                }
                let reps = if (r >> 24) % 6 == 0 { 2 } else { 1 };
                for _ in 0..reps {
                    body.push_str("engine ");
                }
            }
            // Pure tf=1 body-only term ("storage") for all_const multi-term AND queries.
            if (r >> 28) % 6 == 0 {
                body.push_str("storage ");
            }
            // Make Block 1 uniformly long (min_dl >= 36) while Block 0 and Block 2 contain short
            // docs (min_dl <= 4) so whole 4,096-doc block pruning (`can_prune_block` skipping
            // Block 1 into Block 2) and 128-doc sub-block pruning are both guaranteed to fire.
            let in_block_1 = (DOC_LEN_BLOCK_DOCS..DOC_LEN_BLOCK_DOCS * 2).contains(&i);
            let pad_count = if in_block_1 {
                36 + ((r >> 36) as usize % 10)
            } else {
                let sub_bucket = (i / 128) % 5;
                match sub_bucket {
                    0 => 20 + ((r >> 36) as usize % 20),
                    1 => 1 + ((r >> 36) as usize % 4),
                    2 => 30 + ((r >> 36) as usize % 15),
                    3 => 1 + ((r >> 36) as usize % 2),
                    _ => 8 + ((r >> 36) as usize % 12),
                }
            };
            for k in 0..pad_count {
                body.push_str(filler_words[(k + (r as usize)) % filler_words.len()]);
                body.push(' ');
            }
        }

        let prepared = PreparedFtsDoc::from_text(&title, &body, &mut scratch);
        let dl = prepared.doc_len.max(1);
        doc_meta.push((doc_id, dl));
        for pt in &prepared.terms {
            let key: Option<&'static str> = match &*pt.term {
                "solo" => Some("solo"),
                "headline" => Some("headline"),
                "rust" => Some("rust"),
                "engine" => Some("engine"),
                "storage" => Some("storage"),
                "tiepure" => Some("tiepure"),
                "tiesolo" => Some("tiesolo"),
                "tiemulti" => Some("tiemulti"),
                "common" => Some("common"),
                _ => None,
            };
            if let Some(k) = key {
                term_postings.entry(k).or_default().push((
                    doc_id,
                    pt.positions.len() as u32,
                    u32::from(pt.tf_title),
                ));
            }
        }
        bulk.add_doc(doc_id, &title, &body);
    }

    let shard = bulk.into_sorted_shard();
    let base_ref = write_fts_shards_to_segment(
        &vfs,
        FileId(41),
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

    // Verify the segment actually spans 3+ DocLenBlocks with BOTH Dense and Sparse encodings.
    let dir_len = base_reader.meta().doc_len_dir.len();
    assert!(
        dir_len >= 3,
        "expected >= 3 DocLenBlocks for > 2*DOC_LEN_BLOCK_DOCS docs, got {dir_len}"
    );
    let mut saw_dense = false;
    let mut saw_sparse = false;
    for bi in 0..dir_len {
        match base_reader.read_doc_len_block(bi).unwrap().as_ref() {
            DocLenBlock::Dense { .. } => saw_dense = true,
            DocLenBlock::Sparse { .. } => saw_sparse = true,
        }
    }
    assert!(
        saw_dense && saw_sparse,
        "multi-block WAND oracle must cover both Dense and Sparse DocLenBlocks"
    );

    let snap = FtsSnapshot {
        index: idx,
        table: tbl,
        columns: cols,
        base: Some(Arc::clone(&base_reader)),
        deltas: Vec::new(),
        frozen: Vec::new(),
        active: FtsDelta::empty(),
        lower: Timestamp::new(1),
        upper: Timestamp::new(1),
    };

    // Brute-force exact Okapi BM25 reference evaluator.
    let doc_count = snap.doc_count() as f32;
    let avgdl = (snap.total_doc_len() as f32 / doc_count).max(1.0);
    let doc_dl_map: FxMap<u64, u16> = doc_meta.iter().copied().collect();
    let brute_force = |terms: &[&str],
                       within: Option<&Candidates>,
                       limit: usize,
                       include_ties: bool|
     -> (u64, Vec<(u64, f32)>) {
        let mut posting_maps: Vec<FxMap<u64, (u32, u32)>> = Vec::new();
        let mut idfs: Vec<f32> = Vec::new();
        for &t in terms {
            let list = term_postings.get(t).cloned().unwrap_or_default();
            let df = list.len() as f32;
            let idf = ((doc_count - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.0);
            idfs.push(idf);
            let m: FxMap<u64, (u32, u32)> = list
                .into_iter()
                .map(|(d, all, tit)| (d, (all, tit)))
                .collect();
            posting_maps.push(m);
        }
        let mut scored: Vec<(u64, f32)> = Vec::new();
        for &(doc_id, _) in &doc_meta {
            if let Some(w) = within
                && !w.contains(doc_id)
            {
                continue;
            }
            if !posting_maps.iter().all(|m| m.contains_key(&doc_id)) {
                continue;
            }
            let dl = doc_dl_map[&doc_id];
            let mut s = 0.0f32;
            for (ti, m) in posting_maps.iter().enumerate() {
                let (tf_all, tf_title) = m[&doc_id];
                let wtf = (tf_all as f32) + (tf_title as f32);
                s += bm25_term(idfs[ti], wtf, dl, avgdl);
            }
            scored.push((doc_id, s));
        }
        let total = scored.len() as u64;
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if limit == 0 || scored.is_empty() {
            return (total, Vec::new());
        }
        if !include_ties || scored.len() <= limit {
            scored.truncate(limit);
        } else {
            let floor_bits = scored[limit - 1].1.to_bits();
            let keep = scored
                .iter()
                .take_while(|(_, sc)| sc.to_bits() >= floor_bits)
                .count()
                .max(limit);
            scored.truncate(keep);
        }
        (total, scored)
    };

    // Build a `within` filter spanning all 3 blocks (dense 0, dense 1, sparse 2).
    let mut within_all_blocks = Candidates::new();
    for &(doc_id, _) in doc_meta.iter().step_by(3) {
        within_all_blocks.insert(doc_id);
    }

    let queries: &[(&str, &[&str])] = &[
        // MonotoneVisitor: pure tf=1 (no skip_extra) + whole-block pruning of long Block 1
        ("solo", &["solo"]),
        // MonotoneVisitor: pure tf=1 body-only ties across all 3 blocks (hits tie-break pruning)
        ("tiesolo", &["tiesolo"]),
        // MonotoneVisitor: mixed tf=1 & tf>1 with skip_extra + title boost
        ("rust", &["rust"]),
        // MonotoneVisitor: high-tf exact tie docs across all 3 blocks
        ("tiepure", &["tiepure"]),
        // MultiTermVisitor: all_const=true fast path (both body-only tf=1)
        ("solo storage", &["solo", "storage"]),
        // MultiTermVisitor: exact_title_same=true branch ("headline" appears only in title)
        ("headline engine", &["headline", "engine"]),
        // MultiTermVisitor: 2-term AND with title boost + extra_tf + whole-block pruning
        ("rust engine", &["rust", "engine"]),
        // MultiTermVisitor: 3-term AND
        ("rust engine storage", &["rust", "engine", "storage"]),
        // MultiTermVisitor: exact tie docs across all 3 blocks
        ("tiepure tiemulti", &["tiepure", "tiemulti"]),
    ];

    for &(query_str, terms) in queries {
        for within in [None, Some(&within_all_blocks)] {
            for limit in [1usize, 3, 5, 12, 40] {
                for include_ties in [false, true] {
                    let (exp_total, exp_top) = brute_force(terms, within, limit, include_ties);
                    let (got_total, got_top, typo) = if include_ties {
                        snap.search_top_k_with_ties(query_str, within, limit, &res)
                            .unwrap()
                    } else {
                        snap.search_top_k(query_str, within, limit, &res).unwrap()
                    };
                    assert!(!typo, "unexpected typo fallback for {query_str:?}");
                    assert_eq!(
                        got_total, exp_total,
                        "total_hits mismatch for query={query_str:?} limit={limit} ties={include_ties}"
                    );
                    assert_eq!(
                        got_top.len(),
                        exp_top.len(),
                        "top_docs len mismatch for query={query_str:?} limit={limit} ties={include_ties}"
                    );
                    for (rank, (&(gd, gs), &(ed, es))) in
                        got_top.iter().zip(exp_top.iter()).enumerate()
                    {
                        assert_eq!(
                            gd, ed,
                            "doc_id mismatch at rank {rank} for query={query_str:?} limit={limit} ties={include_ties}: got=({gd},{gs}) exp=({ed},{es})"
                        );
                        assert!(
                            (gs - es).abs() <= 1e-5,
                            "score mismatch at rank {rank} for query={query_str:?} doc={gd}: got={gs} exp={es}"
                        );
                    }
                }
            }
        }
    }

    // Cooperative cancellation check inside `for_each_doc_len_block64`.
    struct CancelImmediate;
    impl rizzdb_core::ctx::Resources for CancelImmediate {
        fn reserve(&self, _bytes: usize) -> rizzdb_core::Result<()> {
            Ok(())
        }
        fn release(&self, _bytes: usize) {}
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            Err(rizzdb_core::Error::cancelled(
                rizzdb_core::CancelKind::UserRequest,
            ))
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
    let cancel_err = snap
        .search_top_k("solo", None, 10, &CancelImmediate)
        .expect_err("expected cancellation during multi-block WAND traversal");
    assert!(
        matches!(cancel_err, rizzdb_core::Error::QueryCancelled { .. }),
        "expected QueryCancelled, got {cancel_err:?}"
    );
}
