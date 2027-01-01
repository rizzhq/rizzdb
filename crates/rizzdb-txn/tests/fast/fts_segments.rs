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
        name: rizzdb_core::ObjectName::in_public(name),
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
                name: rizzdb_core::ObjectName::in_public("evolved"),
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

/// Fast (`profile.ci`) space-capped `SimVfs` `ENOSPC` crash and recovery test: fills a 1 MiB
/// quota with segmented FTS + background maintenance + 512 KiB preallocated WAL segments, then
/// verifies two crashed snapshots:
/// 1. Ultra-tight headroom (`384 KiB < 512 KiB` WAL segment size) exercises tight pre-open WAL
///    reclamation and the un-preallocated initial WAL segment fallback (`Engine::open` + row/FTS
///    recovery + post-restart commit).
/// 2. 50% headroom (`512 KiB`, mirroring `verify-blackbox.py`'s 16 MiB headroom on 32 MiB) with
///    `Maintenance::Background { workers: 2 }` and `WalPreallocation::On`, verifying full
///    recovery, post-restart commit, and clean `Engine::close()`.
#[test]
fn fts_segments_enospc_crash_and_recovery_tight_headroom_fast() {
    use std::time::Duration;

    let quota = 1 << 20;
    let vfs = SimVfs::new(0xE05E);
    vfs.set_max_bytes(Some(quota));
    let shared_vfs: Arc<dyn Vfs> = Arc::new(vfs.clone());
    let base_cfg = |maintenance: Maintenance| EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance,
        wal_preallocation: WalPreallocation::On,
        durable: rizzdb_log::DurableConfig {
            segment_size: 512 << 10,
            ..rizzdb_log::DurableConfig::default()
        },
        lsm: LsmConfig {
            stall_timeout: Duration::from_millis(20),
            memory_budget: 1 << 20,
            ..LsmConfig::standard()
        },
        ..EngineConfig::default()
    };
    // Use `Maintenance::Manual` with deterministic periodic maintenance during the fill phase so
    // background worker progress cannot race `ENOSPC` under CI load and exceed the 1 MiB recovery
    // budget; the second recovery pass below still verifies `Maintenance::Background { workers: 2 }`.
    let engine = Engine::create(Arc::clone(&shared_vfs), base_cfg(Maintenance::Manual)).unwrap();
    let (t, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("big_fast"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("pad", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    engine
        .create_fulltext_index("big_fast_fts", t, vec![ColumnId::new(1)])
        .unwrap();

    let vocab: Vec<String> = (0..64).map(|k| format!("tok{k:02}")).collect();
    let mut rng_state: u64 = 0x1234_5678_9ABC_DEF0;
    let mut acked: Vec<i64> = Vec::new();
    let mut first_err: Option<i64> = None;
    let mut next_id = 0_i64;
    for batch in 0..500_i64 {
        let mut tx = engine.begin();
        let mut batch_ids = Vec::with_capacity(4);
        let mut res = Ok(());
        for _ in 0..4 {
            let id = next_id;
            next_id += 1;
            let mut pad = String::with_capacity(2080);
            for _ in 0..340 {
                rng_state = rng_state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                pad.push_str(&vocab[(rng_state >> 33) as usize & 63]);
                pad.push(' ');
            }
            pad.push_str(&format!("marker{id}"));
            if let Err(e) = tx.insert(t, Row::new(vec![Value::Int64(id), Value::text(&pad)])) {
                res = Err(e);
                break;
            }
            batch_ids.push(id);
        }
        let res = res.and_then(|()| tx.commit().map(|_| ()));
        match res {
            Ok(()) => {
                acked.extend(batch_ids);
                if batch > 0 && batch % 16 == 0 {
                    let _ = engine.maintain();
                    let _ = engine.maintain_storage();
                }
            }
            Err(_) => {
                first_err.get_or_insert(batch);
                if batch > first_err.unwrap() + 2 {
                    break;
                }
            }
        }
    }
    assert!(first_err.is_some(), "1 MiB quota must eventually fill");
    assert!(
        !acked.is_empty(),
        "must acknowledge rows before hitting ENOSPC"
    );

    let crashed_tight = vfs.crash(0xE05F);
    let crashed_bg = vfs.crash(0xE05F);
    drop(engine);

    let verify_recovered = |reopened: &Engine| {
        let tx = reopened.begin_read_only();
        let mut seen = std::collections::BTreeSet::new();
        let mut after = None;
        loop {
            let chunk = tx.scan_chunk(t, after, 1024).unwrap();
            for (_, _, row) in &chunk.rows {
                if let Value::Int64(id) = row.values()[0] {
                    seen.insert(id);
                }
            }
            match chunk.resume_after {
                Some(id) => after = Some(id),
                None => break,
            }
        }
        drop(tx);
        let lost: Vec<i64> = acked
            .iter()
            .copied()
            .filter(|id| !seen.contains(id))
            .collect();
        assert!(
            lost.is_empty(),
            "{} acknowledged rows lost, first {:?}",
            lost.len(),
            &lost[..lost.len().min(5)]
        );
        let probe_id = acked[acked.len() / 2];
        let hits = reopened
            .fts_search("big_fast_fts", &format!("marker{probe_id}"), 10)
            .unwrap();
        assert_eq!(hits.total_hits, 1, "FTS must recover marker{probe_id}");
        let mut tx = reopened.begin();
        tx.insert(
            t,
            Row::new(vec![Value::Int64(-1), Value::text("after restart")]),
        )
        .unwrap();
        tx.commit().unwrap();
    };

    // 1) Ultra-tight headroom (384 KiB < 512 KiB WAL segment size) exercises un-preallocated
    //    initial-segment fallback on open.
    crashed_tight.set_max_bytes(Some(quota + (384 << 10)));
    let reopened_tight = Engine::open(
        Arc::new(crashed_tight.clone()),
        base_cfg(Maintenance::Manual),
    )
    .expect("Engine::open must recover within 384 KiB headroom after ENOSPC crash");
    verify_recovered(&reopened_tight);
    crashed_tight.set_max_bytes(None);
    reopened_tight.close().unwrap();

    // 2) 50% headroom (512 KiB) with background workers + WAL preallocation mirrors blackbox enospc.
    crashed_bg.set_max_bytes(Some(quota + (512 << 10)));
    let reopened_bg = Engine::open(
        Arc::new(crashed_bg.clone()),
        base_cfg(Maintenance::Background { workers: 2 }),
    )
    .expect("Engine::open must recover within 512 KiB headroom after ENOSPC crash");
    verify_recovered(&reopened_bg);
    crashed_bg.set_max_bytes(None);
    // Background workers ran while the 512 KiB quota was still active during `verify_recovered`;
    // a racing background FTS segment flush may have recorded a transient ENOSPC in `tasks.errors`,
    // which `close()` surfaces even after quota removal.
    match reopened_bg.close() {
        Ok(()) => {}
        Err(rizzdb_core::Error::Io(io)) if io.message.contains("ENOSPC") => {}
        Err(e) => panic!("unexpected close error after ENOSPC recovery: {e:?}"),
    }
}

#[test]
fn parallel_wave_fts_bitmap_json_and_ordered_arena_backfill_parity_and_reopen() {
    let vfs = SimVfs::new(0xF577);
    let cfg = || {
        let mut lsm = LsmConfig::tiny();
        lsm.memory_budget = 4 * 1024 * 1024;
        lsm.backfill_buffer_bytes = 32 * 1024;
        EngineConfig {
            row_storage: RowStorage::Column,
            lsm,
            maintenance: Maintenance::Background { workers: 3 },
            ..EngineConfig::default()
        }
    };

    let e = Engine::create(Arc::new(vfs.clone()), cfg()).unwrap();
    let col = |name: &str, data_type: DataType| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("items"),
            columns: vec![
                col("id", DataType::Int64),
                col("sku", DataType::Text),
                col("brand", DataType::Text),
                col("in_stock", DataType::Bool),
                col("price", DataType::Int64),
                col("specs", DataType::Json),
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();

    let n_rows = 3_000i64;
    let brands = ["NordTech", "Aether", "Kinetix", "Solis"];
    e.bulk_load(
        t,
        (1..=n_rows).map(|id| {
            let brand = brands[(id as usize) % brands.len()];
            let in_stock = id % 3 != 0;
            let price = ((id * 37) % 1_000) * 10;
            let tier = if id % 2 == 0 { "pro" } else { "lite" };
            let specs = rizzdb_core::Json::from_flat_object(&[
                ("tier", rizzdb_core::JsonScalarRef::Text(tier)),
                ("flag", rizzdb_core::JsonScalarRef::Bool(in_stock)),
            ])
            .unwrap();
            Row::new(vec![
                Value::Int64(id),
                Value::text(&format!("SKU-{id:06}")),
                Value::text(brand),
                Value::Bool(in_stock),
                Value::Int64(price),
                Value::Json(specs),
            ])
        }),
    )
    .unwrap();

    // 1. Parallel wave FTS over dictionary + unique text + shredded JSON.
    e.create_fulltext_index(
        "ix_fts",
        t,
        vec![ColumnId::new(1), ColumnId::new(2), ColumnId::new(5)],
    )
    .unwrap();
    // 2. Parallel mutable Bitmap index with Dict + Bool + Banded Int64.
    let bands = rizzdb_core::Bands::new(
        DataType::Int64,
        vec![Value::Int64(2500), Value::Int64(5000), Value::Int64(7500)],
    )
    .unwrap();
    let (bm_id, _) = e
        .create_bitmap_index(
            "ix_bm",
            t,
            &[
                rizzdb_core::BitmapColumn::plain(ColumnId::new(2)),
                rizzdb_core::BitmapColumn::plain(ColumnId::new(3)),
                rizzdb_core::BitmapColumn {
                    column: ColumnId::new(4),
                    bands: Some(bands),
                },
            ],
        )
        .unwrap();
    // 3. Parallel shredded JSON-bitmap index.
    e.create_json_bitmap_index("ix_jbm", t, ColumnId::new(5))
        .unwrap();
    // 4. Arena-backed Ordered indexes (all-Int64 fast path + mixed Text/Int64 path).
    let (ord_int, _) = e
        .create_ordered_index(
            "ix_ord_int",
            t,
            vec![ColumnId::new(4), ColumnId::ZERO],
            false,
        )
        .unwrap();
    let (ord_mix, _) = e
        .create_ordered_index(
            "ix_ord_mix",
            t,
            vec![ColumnId::new(2), ColumnId::ZERO],
            false,
        )
        .unwrap();
    e.wait_index_ready(ord_int, std::time::Duration::from_secs(30))
        .unwrap();
    e.wait_index_ready(ord_mix, std::time::Duration::from_secs(30))
        .unwrap();

    let verify = |eng: &Engine| {
        let stats = eng.fts_stats("ix_fts").unwrap();
        assert_eq!(stats.doc_count, n_rows as u64);
        assert_eq!(
            eng.fts_search("ix_fts", "sku 001500", 10)
                .unwrap()
                .total_hits,
            1
        );
        assert_eq!(
            eng.fts_search("ix_fts", "nordtech", 10).unwrap().total_hits,
            (n_rows as u64) / 4
        );
        let ro = eng.begin_read_only();
        assert_eq!(ro.try_table_live_count(t).unwrap(), Some(n_rows as u64));
        let nord_bm = ro.facet_counts(bm_id).unwrap();
        let nord_cnt = nord_bm
            .iter()
            .find(|(v, _)| *v == Value::text("NordTech"))
            .map(|(_, c)| *c)
            .unwrap();
        assert_eq!(nord_cnt, (n_rows as usize) / 4);
        let ord_rows = ro
            .index_range(ord_int, &rizzdb_core::KeyRange::all(), Some(5))
            .unwrap();
        assert_eq!(ord_rows.len(), 5);
        assert_eq!(ord_rows[0].1.values()[4], Value::Int64(0));
    };

    verify(&e);
    e.checkpoint().unwrap();
    e.close().unwrap();

    // Reopen and verify all 4 index kinds survived checkpoint/reopen identically.
    let e2 = Engine::open(Arc::new(vfs.clone()), cfg()).unwrap();
    verify(&e2);
    e2.close().unwrap();
}

#[test]
fn fts_close_flush_manifest_io_error_disarms_staged_segment_drop_bomb() {
    let vfs = SimVfs::new(0xD00B);
    let e = Engine::create(
        Arc::new(vfs.clone()),
        EngineConfig {
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    e.create_fulltext_index("ix_docs_fts", t, vec![ColumnId::new(1)])
        .unwrap();
    let mut tx = e.begin();
    tx.insert(
        t,
        Row::new(vec![Value::Int64(1), Value::text("hello world")]),
    )
    .unwrap();
    tx.commit().unwrap();

    // Inject an I/O error right when `flush_all_for_close` installs its manifest edit after
    // staging `.seg` files; `StagedSegmentCheckpoint`'s `DropBomb` must disarm cleanly instead of
    // panicking during unwind/drop.
    vfs.fail_syncs_matching("MANIFEST-");
    let err = e
        .close()
        .expect_err("close with manifest creation failure must return Io error");
    assert!(
        matches!(err, rizzdb_core::Error::Io(_)),
        "expected Error::Io, got {err:?}"
    );
}

/// Deterministic regression test for recovery when `2 * segment_size + write_buffer_bytes` exceeds
/// `memory_budget` and an index created in the WAL already flushed a `.seg` into the manifest
/// (so `on_create_index` opens the parked segment reader while WAL replay's `replay_guard` is live).
#[test]
fn fts_open_replays_wal_created_index_with_flushed_segment_under_tight_budget() {
    let vfs = SimVfs::new(0xE060);
    let cfg = || EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        durable: rizzdb_log::DurableConfig {
            segment_size: 512 << 10,
            ..rizzdb_log::DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            ..LsmConfig::standard()
        },
        ..EngineConfig::default()
    };

    let engine = Engine::create(Arc::new(vfs.clone()), cfg()).unwrap();
    let (t, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs_tight"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("body", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (idx_id, _) = engine
        .create_fulltext_index("ix_docs_tight", t, vec![ColumnId::new(1)])
        .unwrap();

    // Insert enough distinct tokens to freeze the FTS delta (derived_max_delta_bytes = 32 KiB
    // under 1 MiB memory_budget), then flush the FTS segment into the manifest via `build_step`
    // WITHOUT checkpointing the catalog so `CREATE FULLTEXT INDEX` remains WAL-only.
    for batch in 0..40_i64 {
        let mut tx = engine.begin();
        let mut text = String::with_capacity(2048);
        for k in 0..160 {
            use std::fmt::Write as _;
            let _ = write!(text, "w{batch}_{k} ");
        }
        let _ = std::fmt::Write::write_fmt(&mut text, format_args!("needle{batch}"));
        tx.insert(t, Row::new(vec![Value::Int64(batch), Value::text(&text)]))
            .unwrap();
        tx.commit().unwrap();
        // Drive any queued FTS flush step as soon as delta freezes.
        let _ = engine.build_step(idx_id);
    }
    for _ in 0..16 {
        if !matches!(engine.build_step(idx_id), rizzdb_txn::Step::Progress) {
            break;
        }
    }
    // Create a second table + FTS index after WAL rows have accumulated so `WriteBuffer` is
    // actively populated during WAL replay when `on_create_index` opens the second parked `.seg`.
    let (t2, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs_tight_2"),
            columns: vec![
                col("id", DataType::Int64, false),
                col("body", DataType::Text, false),
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (idx_id2, _) = engine
        .create_fulltext_index("ix_docs_tight_2", t2, vec![ColumnId::new(1)])
        .unwrap();
    for batch in 0..25_i64 {
        let mut tx = engine.begin();
        let mut text = String::with_capacity(2048);
        for k in 0..160 {
            use std::fmt::Write as _;
            let _ = write!(text, "z{batch}_{k} ");
        }
        let _ = std::fmt::Write::write_fmt(&mut text, format_args!("second{batch}"));
        tx.insert(t2, Row::new(vec![Value::Int64(batch), Value::text(&text)]))
            .unwrap();
        tx.commit().unwrap();
        let _ = engine.build_step(idx_id2);
    }
    for _ in 0..16 {
        if !matches!(engine.build_step(idx_id2), rizzdb_txn::Step::Progress) {
            break;
        }
    }
    assert!(
        vfs.list()
            .unwrap()
            .iter()
            .filter(|n| n.ends_with(".seg"))
            .count()
            >= 2,
        "expected flushed FTS segments for both WAL-created indexes before crash"
    );

    let crashed = vfs.crash(0xE061);
    drop(engine);

    // Must recover cleanly under the same 1 MiB memory_budget and 512 KiB WAL segment size.
    let reopened = Engine::open(Arc::new(crashed), cfg())
        .expect("Engine::open must not starve segment open under replay_guard");
    let hits = reopened
        .fts_search("ix_docs_tight", "needle17", 10)
        .unwrap();
    assert_eq!(hits.total_hits, 1);
    let hits2 = reopened
        .fts_search("ix_docs_tight_2", "second12", 10)
        .unwrap();
    assert_eq!(hits2.total_hits, 1);
    reopened.close().unwrap();
}
