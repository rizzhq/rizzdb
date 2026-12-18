//! Segmented full-text index lifecycle tests (`ADR-0083`):
//! - Bounded delta flush, delta merge (`<= 4` deltas), and base merge (`>2%` rows),
//! - Native 64-bit `RowId`s (`> u32::MAX`) across search, ranking, ties, MVCC, flush, merge, and reopen,
//! - Crash WAL-tail-only recovery (no full rebuild, `derived_loaded` populated, `derived_rebuilt` empty),
//! - Online backup/restore, `DROP INDEX` checkpoint retirement, P3 corrupt-segment rebuild,
//! - Cross-table commit coverage (`FtsSnapshot::covers`) and MVCC historical dirty recheck.

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
use rizzdb_log::files::{FileKind, file_name};
use rizzdb_log::manifest::{IndexSegmentFamily, RepKey};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{
    BackupOptions, Engine, EngineConfig, LsmConfig, Maintenance, RowStorage, WalPreallocation,
};

fn col(name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable,
    }
}

fn docs_table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            col("id", DataType::Int64, false),
            col("title", DataType::Text, false),
            col("body", DataType::Text, false),
        ],
        primary_key: vec![ColumnId::new(0)],
    }
}

fn cfg(storage: RowStorage, mem_budget: u64) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        maintenance: Maintenance::Manual,
        wal_preallocation: WalPreallocation::Off,
        lsm: LsmConfig {
            memory_budget: mem_budget,
            ..LsmConfig::tiny()
        },
        ..EngineConfig::default()
    }
}

fn verify_fts_all_paths(engine: &Engine, index_name: &str, query: &str, expected_ids: &[i64]) {
    let hits = engine
        .fts_search(index_name, query, 100)
        .expect("fts_search failed");
    assert_eq!(
        hits.total_hits as usize,
        expected_ids.len(),
        "query={query}"
    );
    let mut got: Vec<i64> = hits
        .rows
        .iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(v) => v,
            _ => panic!("expected Int64 id"),
        })
        .collect();
    got.sort_unstable();
    let mut want = expected_ids.to_vec();
    want.sort_unstable();
    assert_eq!(got, want, "fts_search mismatch for query={query}");

    let ro = engine.begin_read_only();
    let scored = ro
        .fts_rank_scored(index_name, query, None, 100)
        .expect("fts_rank_scored failed");
    assert_eq!(scored.len(), expected_ids.len(), "fts_rank_scored len");
    let tied = ro
        .fts_rank_scored_with_ties(index_name, query, None, 100)
        .expect("fts_rank_scored_with_ties failed");
    assert_eq!(
        tied.len(),
        expected_ids.len(),
        "fts_rank_scored_with_ties len"
    );
}

#[test]
fn fts_segments_64bit_row_ids_mvcc_flush_merge_and_reopen() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x7010 + storage as u64));
        let engine = Engine::create(Arc::clone(&vfs), cfg(storage, 512 * 1024)).unwrap();
        let (t, _) = engine.create_table(docs_table("docs64")).unwrap();
        let (other, _) = engine.create_table(docs_table("other_tbl")).unwrap();

        // Advance sequence past u32::MAX before inserting any rows so every RowId is genuinely 64-bit!
        let high_base = u64::from(u32::MAX) + 10_000;
        engine.test_advance_table_sequence(t, high_base).unwrap();

        let (idx_id, _) = engine
            .create_fulltext_index("docs64_fts", t, vec![ColumnId::new(1), ColumnId::new(2)])
            .unwrap();

        // Insert initial 64-bit rows.
        let mut rids = Vec::new();
        {
            let mut tx = engine.begin();
            let r1 = tx
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(1),
                        Value::text("Quantum Laptop"),
                        Value::text("titanium oled ultrabook"),
                    ]),
                )
                .unwrap();
            let r2 = tx
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(2),
                        Value::text("Quantum Audio"),
                        Value::text("planar magnetic headphones"),
                    ]),
                )
                .unwrap();
            let r3 = tx
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(3),
                        Value::text("Studio Monitor"),
                        Value::text("quantum dot display panel"),
                    ]),
                )
                .unwrap();
            tx.commit().unwrap();
            assert!(r1.sequence >= high_base);
            assert!(r2.sequence >= high_base);
            assert!(r3.sequence >= high_base);
            rids.extend([r1, r2, r3]);
        }

        // Cross-table commit must NEVER break FtsSnapshot::covers for snapshots after it!
        {
            let mut tx = engine.begin();
            tx.insert(
                other,
                Row::new(vec![
                    Value::Int64(999),
                    Value::text("unrelated"),
                    Value::text("commit"),
                ]),
            )
            .unwrap();
            tx.commit().unwrap();
        }
        verify_fts_all_paths(&engine, "docs64_fts", "quantum", &[1, 2, 3]);
        verify_fts_all_paths(&engine, "docs64_fts", "quant*", &[1, 2, 3]);
        verify_fts_all_paths(&engine, "docs64_fts", "\"quantum dot\"", &[3]);
        verify_fts_all_paths(&engine, "docs64_fts", "quantm", &[1, 2, 3]);

        // Pin historical MVCC snapshot before mutations and checkpoint/merge.
        let old_snap = engine.begin_read_only();

        // Update r1, delete r2, insert r4 at an even higher 64-bit sequence (spanning >16-bit chunk).
        engine
            .test_advance_table_sequence(t, high_base + 200_000)
            .unwrap();
        {
            let mut tx = engine.begin();
            tx.update(
                t,
                rids[0],
                Row::new(vec![
                    Value::Int64(1),
                    Value::text("Carbon Laptop"),
                    Value::text("matte screen"),
                ]),
            )
            .unwrap();
            tx.delete(t, rids[1]).unwrap();
            let r4 = tx
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(4),
                        Value::text("Quantum Workstation"),
                        Value::text("ecc memory"),
                    ]),
                )
                .unwrap();
            assert!(r4.sequence >= high_base + 200_000);
            // Uncommitted own-writes visibility (64-bit RowIds) BEFORE commit:
            let own = tx.fts_search("docs64_fts", "quantum", None, 20).unwrap();
            assert_eq!(own.total_hits, 2);
            let mut own_ids: Vec<i64> = own
                .rows
                .iter()
                .map(|(_, r)| match r.values()[0] {
                    Value::Int64(v) => v,
                    _ => panic!(),
                })
                .collect();
            own_ids.sort_unstable();
            assert_eq!(own_ids, vec![3, 4]);
            tx.commit().unwrap();
        }

        // Flush to manifest `.seg` files via checkpoint while `old_snap` is still pinned!
        engine.checkpoint_flushing().unwrap();
        while engine.maintain_storage() {}

        // Verify manifest registered `IndexSegmentFamily::Fulltext`.
        let man = engine.current_manifest();
        let entry = man.index_segments.get(&idx_id).expect("FTS manifest entry");
        assert_eq!(entry.family, IndexSegmentFamily::Fulltext);
        assert!(entry.base.is_some() || !entry.deltas.is_empty());

        // Historical MVCC snapshot must still see exact pre-mutation 64-bit hits (1, 2, 3)!
        let old_hits = old_snap
            .fts_search("docs64_fts", "quantum", None, 20)
            .unwrap();
        assert_eq!(old_hits.total_hits, 3, "[{storage:?}] MVCC old_snap");
        drop(old_snap);

        // Current snapshot sees updated 64-bit hits (3, 4), and title match (4) outranks body match (3).
        let cur = engine.fts_search("docs64_fts", "quantum", 20).unwrap();
        assert_eq!(cur.total_hits, 2, "[{storage:?}] current 64-bit hits");
        assert_eq!(cur.rows[0].1.values()[0], Value::Int64(4));
        assert_eq!(cur.rows[1].1.values()[0], Value::Int64(3));
        assert_eq!(cur.ids[0].sequence, high_base + 200_000);

        engine.close().unwrap();

        // Clean reopen must load directly from manifest with ZERO rebuild.
        let reopened = Engine::open(Arc::clone(&vfs), cfg(storage, 512 * 1024)).unwrap();
        let rep = reopened.recovery_report();
        assert!(
            rep.derived_loaded.contains(&RepKey::Index(idx_id)),
            "[{storage:?}] clean reopen must load FTS from manifest"
        );
        assert!(
            rep.derived_rebuilt.is_empty(),
            "[{storage:?}] clean reopen must not rebuild FTS: {:?}",
            rep.derived_rebuilt
        );
        verify_fts_all_paths(&reopened, "docs64_fts", "quantum", &[3, 4]);
        verify_fts_all_paths(&reopened, "docs64_fts", "carbon", &[1]);
        verify_fts_all_paths(&reopened, "docs64_fts", "planar", &[]);
        reopened.close().unwrap();
    }
}

#[test]
fn fts_segments_crash_wal_tail_recovery_p3_corruption_backup_and_drop() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(0x7020 + storage as u64);
        let shared_vfs: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let engine = Engine::create(Arc::clone(&shared_vfs), cfg(storage, 512 * 1024)).unwrap();
        let (t, _) = engine.create_table(docs_table("articles")).unwrap();
        let (idx_id, _) = engine
            .create_fulltext_index("articles_fts", t, vec![ColumnId::new(1), ColumnId::new(2)])
            .unwrap();

        // Seed initial rows and checkpoint so base `.seg` is durable in manifest.
        let mut rids = Vec::new();
        {
            let mut tx = engine.begin();
            for i in 0..25i64 {
                let r = tx
                    .insert(
                        t,
                        Row::new(vec![
                            Value::Int64(i),
                            Value::text(&format!("Base Article {i}")),
                            Value::text(if i % 5 == 0 {
                                "rust database engine"
                            } else {
                                "general storage notes"
                            }),
                        ]),
                    )
                    .unwrap();
                rids.push(r);
            }
            tx.commit().unwrap();
        }
        engine.checkpoint_flushing().unwrap();

        // Commit uncheckpointed WAL-tail mutations (insert + update + delete), then CRASH!
        {
            let mut tx = engine.begin();
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(100),
                    Value::text("Crash Tail Rust"),
                    Value::text("wal recovery test"),
                ]),
            )
            .unwrap();
            tx.update(
                t,
                rids[0],
                Row::new(vec![
                    Value::Int64(0),
                    Value::text("Updated Base Zero"),
                    Value::text("no longer matching"),
                ]),
            )
            .unwrap();
            tx.delete(t, rids[5]).unwrap();
            tx.commit().unwrap();
        }
        let crashed = vfs.crash(0x9000 + storage as u64);
        drop(engine);

        // Crash reopen: must load FTS from manifest and replay ONLY the WAL tail (zero rebuild!).
        let recovered_vfs: Arc<dyn Vfs> = Arc::new(crashed.clone());
        let reopened = Engine::open(Arc::clone(&recovered_vfs), cfg(storage, 512 * 1024)).unwrap();
        let rep = reopened.recovery_report();
        assert!(
            rep.derived_loaded.contains(&RepKey::Index(idx_id)),
            "[{storage:?}] crash reopen must load FTS from manifest"
        );
        assert!(
            rep.derived_rebuilt.is_empty(),
            "[{storage:?}] crash reopen must NOT rebuild FTS: {:?}",
            rep.derived_rebuilt
        );
        // Originally i=0,5,10,15,20 matched "rust"; 0 was updated away, 5 deleted, 100 inserted -> 10,15,20,100.
        verify_fts_all_paths(&reopened, "articles_fts", "rust", &[10, 15, 20, 100]);

        // Online backup & restore must carry manifest-registered FTS `.seg` files cleanly.
        let backup_vfs = SimVfs::new(0x7030 + storage as u64);
        let shared_backup: Arc<dyn Vfs> = Arc::new(backup_vfs.clone());
        reopened
            .backup(Arc::clone(&shared_backup), BackupOptions::default())
            .unwrap();
        let restored = Engine::open(Arc::clone(&shared_backup), cfg(storage, 512 * 1024)).unwrap();
        assert!(
            restored
                .recovery_report()
                .derived_loaded
                .contains(&RepKey::Index(idx_id)),
            "[{storage:?}] backup restore must load FTS from manifest"
        );
        verify_fts_all_paths(&restored, "articles_fts", "rust", &[10, 15, 20, 100]);
        restored.close().unwrap();

        // Corrupt an FTS `.seg` file's footer -> P3 recovery must rebuild cleanly on reopen!
        reopened.close().unwrap();
        let names = recovered_vfs.list().unwrap();
        let manifest = rizzdb_log::manifest::newest_valid_manifest(recovered_vfs.as_ref(), &names)
            .unwrap()
            .expect("manifest after close");
        let fts_seg_ids: Vec<_> = manifest
            .index_segments
            .get(&idx_id)
            .unwrap()
            .files()
            .map(|(_, f)| f.id)
            .collect();
        assert!(!fts_seg_ids.is_empty());
        let corrupt_name = file_name(fts_seg_ids[0], FileKind::IndexSegment);
        {
            let f = recovered_vfs.open_read(&corrupt_name).unwrap();
            let len = f.len().unwrap() as usize;
            let mut raw = f.read_at(0, len).unwrap();
            drop(f);
            let n = raw.len();
            raw[n - 1] ^= 0xff;
            let _ = recovered_vfs.remove(&corrupt_name);
            let mut wf = recovered_vfs.create(&corrupt_name).unwrap();
            wf.append(&raw).unwrap();
            wf.sync().unwrap();
            recovered_vfs.sync_dir().unwrap();
        }
        let rebuilt = Engine::open(Arc::clone(&recovered_vfs), cfg(storage, 512 * 1024)).unwrap();
        assert!(
            rebuilt
                .recovery_report()
                .derived_rebuilt
                .iter()
                .any(|(k, _)| *k == RepKey::Index(idx_id)),
            "[{storage:?}] corrupt FTS segment must trigger P3 rebuild"
        );
        verify_fts_all_paths(&rebuilt, "articles_fts", "rust", &[10, 15, 20, 100]);

        // DROP INDEX + checkpoint must remove manifest entry and retire all FTS `.seg` files!
        rebuilt.drop_index(idx_id).unwrap();
        rebuilt.checkpoint().unwrap();
        assert!(
            !rebuilt
                .current_manifest()
                .index_segments
                .contains_key(&idx_id)
        );
        let segs_left: Vec<_> = recovered_vfs
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| n.ends_with(".seg"))
            .collect();
        assert!(
            segs_left.is_empty(),
            "[{storage:?}] DROP INDEX + checkpoint must retire FTS .seg files: {segs_left:?}"
        );
        rebuilt.close().unwrap();
    }
}

#[test]
fn fts_segments_delta_merge_and_base_merge_keep_segment_count_and_memory_bounded() {
    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x7099));
    let engine = Engine::create(Arc::clone(&vfs), cfg(RowStorage::Column, 512 * 1024)).unwrap();
    let (t, _) = engine.create_table(docs_table("merge_docs")).unwrap();
    let (idx_id, _) = engine
        .create_fulltext_index("merge_fts", t, vec![ColumnId::new(1), ColumnId::new(2)])
        .unwrap();

    // Commit 12 distinct batches with many unique terms so multiple deltas freeze, flush, merge
    // (keeping delta count <= 4), and fold into base (>2% threshold).
    for b in 0..12i64 {
        let mut tx = engine.begin();
        for j in 0..35i64 {
            let id = b * 35 + j;
            let mut body = String::with_capacity(512);
            for k in 0..25 {
                use std::fmt::Write;
                let _ = write!(&mut body, "tok{id}_{k} ");
            }
            if id % 10 == 0 {
                body.push_str("sharedneedle");
            }
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(id),
                    Value::text(&format!("batch{b} doc{id}")),
                    Value::text(&body),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        while engine.maintain_storage() {}
    }
    engine.checkpoint_flushing().unwrap();
    while engine.maintain_storage() {}

    let man = engine.current_manifest();
    let entry = man.index_segments.get(&idx_id).expect("FTS manifest entry");
    assert!(
        entry.deltas.len() <= 4,
        "FTS delta count must stay bounded <= 4, got {}",
        entry.deltas.len()
    );
    assert!(
        engine.representation_bytes().fts < 128 * 1024,
        "resident FTS memory must stay bounded, got {}",
        engine.representation_bytes().fts
    );

    let hits = engine.fts_search("merge_fts", "sharedneedle", 100).unwrap();
    assert_eq!(hits.total_hits, 42);
    let specific = engine.fts_search("merge_fts", "tok419_24", 10).unwrap();
    assert_eq!(specific.total_hits, 1);
    assert_eq!(specific.rows[0].1.values()[0], Value::Int64(419));
    engine.close().unwrap();
}

#[test]
fn fts_segments_delta_merge_without_base_merge_preserves_doc_count_and_manifest() {
    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x7101));
    let engine =
        Engine::create(Arc::clone(&vfs), cfg(RowStorage::Column, 4 * 1024 * 1024)).unwrap();
    let (t, _) = engine.create_table(docs_table("dm_docs")).unwrap();
    {
        let mut tx = engine.begin();
        for i in 0..500i64 {
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("baseitem{i}")),
                    Value::text("commonbase"),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let (idx_id, _) = engine
        .create_fulltext_index("dm_fts", t, vec![ColumnId::new(1), ColumnId::new(2)])
        .unwrap();
    engine.checkpoint_flushing().unwrap();

    // Flush 6 tiny 1-row deltas (total 6 rows <= 2% of 500 = 10 -> triggers MergePlan::DeltaMerge!).
    for d in 0..6i64 {
        let mut tx = engine.begin();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(1000 + d),
                Value::text(&format!("deltatok{d}")),
                Value::text("commonbase"),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
        engine.checkpoint_flushing().unwrap();
    }
    while engine.maintain_storage() {}

    let man = engine.current_manifest();
    let entry = man.index_segments.get(&idx_id).expect("FTS entry");
    assert!(entry.base.is_some(), "base segment must remain present");
    assert!(
        entry.deltas.len() <= 4,
        "DeltaMerge must collapse >4 small deltas into 1 delta, got {}",
        entry.deltas.len()
    );
    let stats = engine.fts_stats("dm_fts").unwrap();
    assert_eq!(
        stats.doc_count, 506,
        "DeltaMerge must never double-count base"
    );
    let hits = engine.fts_search("dm_fts", "commonbase", 10).unwrap();
    assert_eq!(hits.total_hits, 506);
    for d in 0..6i64 {
        let h = engine
            .fts_search("dm_fts", &format!("deltatok{d}"), 5)
            .unwrap();
        assert_eq!(h.total_hits, 1);
    }
    engine.close().unwrap();
}

#[test]
fn fts_segments_schema_evolution_add_column_default_crash_replay() {
    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = SimVfs::new(0x7110 + storage as u64);
        let shared_vfs: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let engine = Engine::create(Arc::clone(&shared_vfs), cfg(storage, 512 * 1024)).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: "evolved".into(),
                columns: vec![
                    col("id", DataType::Int64, false),
                    col("title", DataType::Text, false),
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (r0, r1) = {
            let mut tx = engine.begin();
            let r0 = tx
                .insert(t, Row::new(vec![Value::Int64(1), Value::text("alpha")]))
                .unwrap();
            let r1 = tx
                .insert(t, Row::new(vec![Value::Int64(2), Value::text("beta")]))
                .unwrap();
            tx.commit().unwrap();
            (r0, r1)
        };
        // Evolve schema with a DEFAULT text column; existing stored rows remain 2-slot physical rows.
        engine
            .add_column(
                t,
                col("body", DataType::Text, false),
                Value::text("quantumdefault"),
            )
            .unwrap();
        let (_idx_id, _) = engine
            .create_fulltext_index("evolved_fts", t, vec![ColumnId::new(1), ColumnId::new(2)])
            .unwrap();
        engine.checkpoint_flushing().unwrap();
        assert_eq!(
            engine
                .fts_search("evolved_fts", "quantumdefault", 10)
                .unwrap()
                .total_hits,
            2
        );

        // Update r0 to clear body, delete r1, then crash before checkpoint so WAL replay runs.
        {
            let mut tx = engine.begin();
            tx.update(
                t,
                r0,
                Row::new(vec![Value::Int64(1), Value::text("alpha"), Value::text("")]),
            )
            .unwrap();
            tx.delete(t, r1).unwrap();
            tx.commit().unwrap();
        }
        let crashed = vfs.crash(0x7120 + storage as u64);
        drop(engine);

        let reopened = Engine::open(Arc::new(crashed), cfg(storage, 512 * 1024)).unwrap();
        assert_eq!(
            reopened
                .fts_search("evolved_fts", "quantumdefault", 10)
                .unwrap()
                .total_hits,
            0,
            "[{storage:?}] WAL replay must materialize ADD COLUMN default pre-image"
        );
        assert_eq!(
            reopened
                .fts_search("evolved_fts", "alpha", 10)
                .unwrap()
                .total_hits,
            1
        );
        assert_eq!(reopened.fts_stats("evolved_fts").unwrap().doc_count, 1);
        reopened.close().unwrap();
    }
}

#[test]
fn fts_segments_prefix_expansion_not_starved_by_dead_or_earlier_layer_terms() {
    let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x7130));
    let engine = Engine::create(Arc::clone(&vfs), cfg(RowStorage::Lsm, 4 * 1024 * 1024)).unwrap();
    let (t, _) = engine.create_table(docs_table("pfx_docs")).unwrap();
    let mut rids = Vec::new();
    {
        let mut tx = engine.begin();
        for i in 0..150i64 {
            let r = tx
                .insert(
                    t,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::text(&format!("preb{i:03}")),
                        Value::text("body"),
                    ]),
                )
                .unwrap();
            rids.push(r);
        }
        tx.commit().unwrap();
    }
    let (_idx, _) = engine
        .create_fulltext_index("pfx_fts", t, vec![ColumnId::new(1), ColumnId::new(2)])
        .unwrap();
    engine.checkpoint_flushing().unwrap();

    // Delete first 135 terms from base and add 5 lexicographically earlier terms in a live delta.
    {
        let mut tx = engine.begin();
        for &rid in &rids[..135] {
            tx.delete(t, rid).unwrap();
        }
        for i in 0..5i64 {
            tx.insert(
                t,
                Row::new(vec![
                    Value::Int64(1000 + i),
                    Value::text(&format!("prea{i:03}")),
                    Value::text("body"),
                ]),
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // Prefix "pre*" must find all 5 newer-layer `prea*` + all 15 surviving base `preb135..149` = 20 hits!
    let hits = engine.fts_search("pfx_fts", "pre*", 100).unwrap();
    assert_eq!(
        hits.total_hits, 20,
        "dead base terms must not starve live base or newer-layer prefix terms"
    );
    engine.close().unwrap();
}
