use super::*;
use crate::{Engine, EngineConfig};
use rizzdb_core::{ColumnDef, DataType, TableDefInput};
use rizzdb_log::SimVfs;

#[test]
fn missing_index_row_returns_storage_corrupted_and_reset_clears_mem_guard() {
    let vfs = Arc::new(SimVfs::new(9201));
    let e = Engine::create(vfs, EngineConfig::default()).unwrap();
    let (tid, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("t"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "payload".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();

    let mut tx = e.begin();
    // `missing_index_row` must return `Error::StorageCorrupted` instead of panicking.
    let err = tx
        .missing_index_row(RowId::new(999))
        .expect_err("missing_index_row must return Err");
    assert!(
        matches!(err, Error::StorageCorrupted(_)),
        "expected StorageCorrupted, got {err:?}"
    );

    // Insert inline rows (< 16 KiB `inline_value_threshold`) to charge `write_mem_guard` plus
    // one out-of-row blob to exercise `staged_blobs`, then verify `rollback_to_fresh_snapshot`
    // zeroes `write_mem_guard`, clears `staged_blobs`/`delete_preimages`, and rotates `txn_id`.
    let inline_val = "x".repeat(2 * 1024);
    for i in 0..20i64 {
        tx.insert(
            tid,
            Row::new(vec![Value::Int64(i), Value::text(&inline_val)]),
        )
        .unwrap();
    }
    let blob_val = "b".repeat(64 * 1024);
    tx.insert(
        tid,
        Row::new(vec![Value::Int64(100), Value::text(&blob_val)]),
    )
    .unwrap();
    assert!(
        tx.state.write_mem_guard.bytes() > 0,
        "write_mem_guard must be charged after inline inserts"
    );
    assert!(tx.state.staged_blobs.is_some());
    let old_id = tx.txn_id();
    tx.rollback_to_fresh_snapshot().unwrap();
    assert_eq!(
        tx.state.write_mem_guard.bytes(),
        0,
        "write_mem_guard must be zeroed on rollback_to_fresh_snapshot"
    );
    assert!(tx.state.staged_blobs.is_none());
    assert!(tx.state.delete_preimages.is_empty());
    assert_ne!(tx.txn_id(), old_id);
    assert_eq!(
        e.memory_manager()
            .active_consumers(rizzdb_core::MemoryClass::TxnSpill),
        0,
        "rollback_to_fresh_snapshot must unregister TxnSpill consumer"
    );
}

#[test]
fn concurrent_txns_share_txn_spill_budget_and_enforce_staged_ddl_brake() {
    let vfs = Arc::new(SimVfs::new(9202));
    // 4 MiB total budget -> 256 KiB TxnSpill share (1/16).
    let mut cfg = EngineConfig::default();
    cfg.lsm.memory_budget = 4 << 20;
    cfg.write_set_spill_bytes = 8 << 20; // high local cap so fair_budget + share drive spilling
    let e = Engine::create(vfs, cfg).unwrap();
    let mut tables = Vec::new();
    for idx in 0..4 {
        let (tid, _) = e
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public(format!("t{idx}")),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "payload".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        tables.push(tid);
    }
    let tid = tables[0];
    let mm = e.memory_manager();
    let share = mm.share(rizzdb_core::MemoryClass::TxnSpill);
    assert_eq!(share, 256 << 10);

    // Read-only and idle read-write transactions must NOT register TxnSpill consumers.
    let ro = e.begin_read_only();
    let idle = e.begin();
    assert_eq!(mm.active_consumers(rizzdb_core::MemoryClass::TxnSpill), 0);
    drop(ro);
    drop(idle);

    // Four concurrent writing transactions dynamically divide the 256 KiB share (64 KiB each),
    // spill before exceeding the class share, commit cleanly, and release back to 0.
    let mut txns: Vec<_> = (0..4).map(|_| e.begin()).collect();
    let payload = "p".repeat(4 * 1024);
    for round in 0..32i64 {
        for (idx, tx) in txns.iter_mut().enumerate() {
            let key = (idx as i64) * 10_000 + round;
            tx.insert(
                tables[idx],
                Row::new(vec![Value::Int64(key), Value::text(&payload)]),
            )
            .unwrap();
            assert!(
                mm.used(rizzdb_core::MemoryClass::TxnSpill) <= share,
                "TxnSpill usage {} exceeded share {share}",
                mm.used(rizzdb_core::MemoryClass::TxnSpill)
            );
        }
        if round == 0 {
            assert_eq!(mm.active_consumers(rizzdb_core::MemoryClass::TxnSpill), 4);
            assert_eq!(
                mm.fair_budget(rizzdb_core::MemoryClass::TxnSpill, 64 << 10),
                64 << 10
            );
        }
    }
    // Each transaction inserted ~128 KiB (> 64 KiB fair_budget), so every one must have spilled.
    for tx in &txns {
        assert!(
            tx.state.overlay.is_spilled(),
            "concurrent txn must spill under shared fair_budget"
        );
    }
    for tx in txns {
        tx.commit().unwrap();
    }
    assert_eq!(mm.active_consumers(rizzdb_core::MemoryClass::TxnSpill), 0);
    assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);

    // Staged DDL spills cleanly within the TxnSpill share and commits atomically via chunked
    // `KIND_CATALOG_AND_COMMIT` v2 WAL frames without exceeding `share`.
    let mut ddl_tx = e.begin();
    let staged_tid = ddl_tx
        .create_table_with_unique_indexes(
            TableDefInput {
                name: rizzdb_core::ObjectName::in_public("staged_t"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "payload".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            },
            None,
            rizzdb_core::TableConstraints::default(),
            Vec::new(),
            false,
        )
        .unwrap()
        .unwrap();
    // Keep payload below `DEFAULT_INLINE_VALUE_THRESHOLD` (4 KiB) so rows stay inline in the
    // write set and force `SpilledWriteSet` spilling under the 256 KiB `TxnSpill` share.
    let big = "d".repeat(3 * 1024);
    for k in 0..128i64 {
        ddl_tx
            .insert(
                staged_tid,
                Row::new(vec![Value::Int64(50_000 + k), Value::text(&big)]),
            )
            .unwrap();
        assert!(
            mm.used(rizzdb_core::MemoryClass::TxnSpill) <= share,
            "staged DDL TxnSpill usage {} exceeded share {share}",
            mm.used(rizzdb_core::MemoryClass::TxnSpill)
        );
    }
    assert!(
        ddl_tx.state.overlay.is_spilled(),
        "staged DDL writes exceeding TxnSpill share must spill to disk"
    );
    ddl_tx.commit().unwrap().unwrap();
    assert_eq!(mm.active_consumers(rizzdb_core::MemoryClass::TxnSpill), 0);
    assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);
    let ro_after = e.begin_read_only();
    let committed_staged = ro_after
        .table(&rizzdb_core::ObjectName::in_public("staged_t"))
        .unwrap();
    assert_eq!(ro_after.scan(committed_staged).unwrap().len(), 128);
    let _ = tid;
}

#[test]
fn undo_bytes_and_delete_preimages_respect_txn_spill_budget() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0x7001));
    let mut cfg = EngineConfig::default();
    cfg.lsm.memory_budget = 512 << 10;
    cfg.write_set_spill_bytes = 64 << 10;
    let engine = Engine::create(vfs, cfg).unwrap();
    let (t, _) = engine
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
                    nullable: false,
                },
                ColumnDef {
                    name: "pad".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    engine
        .create_index("items_cat_bm", t, ColumnId::new(1))
        .unwrap();

    let big = "a".repeat(3 * 1024);
    let mut init = engine.begin();
    for i in 0..8i64 {
        init.insert(
            t,
            Row::new(vec![Value::Int64(i), Value::text("c1"), Value::text(&big)]),
        )
        .unwrap();
    }
    init.commit().unwrap().unwrap();

    // 1. Delete pre-images must track exact Row::heap_bytes() and account in TxnSpill.
    let mut del_tx = engine.begin();
    let (rid0, _) = del_tx.get_by_pk(t, &[Value::Int64(0)]).unwrap().unwrap();
    del_tx.delete(t, rid0).unwrap();
    assert!(
        del_tx.state.delete_preimages_bytes >= 3 * 1024,
        "delete_preimages_bytes {} must reflect actual Row heap bytes",
        del_tx.state.delete_preimages_bytes
    );
    assert!(
        del_tx.state.write_mem_guard.bytes() >= del_tx.state.delete_preimages_bytes as u64,
        "write_mem_guard {} must cover delete_preimages_bytes {}",
        del_tx.state.write_mem_guard.bytes(),
        del_tx.state.delete_preimages_bytes
    );
    drop(del_tx);

    // 2. Repeated overwrites under a savepoint must charge undo_bytes to write_mem_guard.
    let mut sp_tx = engine.begin();
    let sp = sp_tx.savepoint();
    let (rid1, _) = sp_tx.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap();
    sp_tx
        .update(
            t,
            rid1,
            Row::new(vec![Value::Int64(1), Value::text("c2"), Value::text(&big)]),
        )
        .unwrap();
    sp_tx
        .update(
            t,
            rid1,
            Row::new(vec![Value::Int64(1), Value::text("c3"), Value::text(&big)]),
        )
        .unwrap();
    assert!(sp_tx.state.undo_bytes >= 3 * 1024);
    assert!(
        sp_tx.state.write_mem_guard.bytes() >= sp_tx.state.undo_bytes as u64,
        "write_mem_guard {} must cover undo_bytes {}",
        sp_tx.state.write_mem_guard.bytes(),
        sp_tx.state.undo_bytes
    );
    sp_tx.rollback_to(sp);
    drop(sp_tx);
    assert_eq!(
        engine
            .memory_manager()
            .used(rizzdb_core::MemoryClass::TxnSpill),
        0
    );
}

#[test]
fn fallback_unique_lookup_and_facets_honour_cancel_and_overlay() {
    struct CancelledRes;
    impl rizzdb_core::ctx::Resources for CancelledRes {
        fn check_cancel(&self) -> Result<()> {
            Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
        }
        fn reserve(&self, _bytes: usize) -> Result<()> {
            Ok(())
        }
        fn release(&self, _bytes: usize) {}
        fn metered(&self) -> bool {
            false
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

    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0x7002));
    let engine = Engine::create(
        vfs,
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("u"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "code".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "blob".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "uq".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    let (bm_id, _) = engine
        .create_index("u_code_bm", t, ColumnId::new(1))
        .unwrap();

    let big_blob = "z".repeat(16 * 1024);
    let mut w = engine.begin();
    for i in 0..10i64 {
        w.insert(
            t,
            Row::new(vec![
                Value::Int64(i),
                Value::text(&format!("k{}", i % 3)),
                Value::text(&big_blob),
                Value::Int64(i * 10),
            ]),
        )
        .unwrap();
    }
    w.commit().unwrap().unwrap();

    // Create a unique index while Manual maintenance leaves it backfilling, forcing the
    // streaming fallback scan path in `row_id_by_unique_index` / `assert_unique_index_exists`.
    let (uq_id, _) = engine
        .create_ordered_index("u_uq_idx", t, vec![ColumnId::new(3)], true)
        .unwrap();

    // Non-cancelled fallback lookup & facets with own overlay writes must match truth.
    let mut tx = engine.begin();
    tx.insert(
        t,
        Row::new(vec![
            Value::Int64(99),
            Value::text("k_own"),
            Value::text("small"),
            Value::Int64(990),
        ]),
    )
    .unwrap();
    let probe_row = Row::new(vec![
        Value::Int64(99),
        Value::text("k_own"),
        Value::text("small"),
        Value::Int64(990),
    ]);
    assert!(
        tx.row_id_by_unique_index(t, uq_id, &probe_row)
            .unwrap()
            .is_some()
    );
    assert!(tx.assert_unique_index_exists(t, uq_id, &probe_row).unwrap());

    let looked = tx
        .lookup_by_scan_unguarded(bm_id, &Value::text("k_own"))
        .unwrap();
    assert_eq!(looked.len(), 1);
    let facets = tx.facets_by_scan_unguarded(bm_id).unwrap();
    let total: usize = facets.iter().map(|(_, c)| *c).sum();
    assert_eq!(total, 11);

    // Pre-cancelled statement must abort fallback scans immediately.
    let _stmt_guard = tx.enter_statement(rizzdb_core::ctx::SharedResources::new(Arc::new(
        CancelledRes,
    )));
    let committed_probe = Row::new(vec![
        Value::Int64(5),
        Value::text("k2"),
        Value::text("x"),
        Value::Int64(50),
    ]);
    assert!(matches!(
        tx.row_id_by_unique_index(t, uq_id, &committed_probe),
        Err(Error::QueryCancelled { .. })
    ));
    assert!(matches!(
        tx.assert_unique_index_exists(t, uq_id, &committed_probe),
        Err(Error::QueryCancelled { .. })
    ));
    assert!(matches!(
        tx.lookup_by_scan_unguarded(bm_id, &Value::text("k0")),
        Err(Error::QueryCancelled { .. })
    ));
    assert!(matches!(
        tx.facets_by_scan_unguarded(bm_id),
        Err(Error::QueryCancelled { .. })
    ));
}

#[test]
fn keyless_savepoint_spill_strips_cancelled_write_undo_and_keeps_undo_bytes_exact() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(rizzdb_log::SimVfs::new(0));
    let cfg = EngineConfig {
        write_set_spill_bytes: 64 << 10,
        ..EngineConfig::default()
    };
    let engine = Engine::create(vfs, cfg).expect("create");
    let (t, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("keyless_sp"),
            columns: vec![ColumnDef {
                name: "payload".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            }],
            primary_key: vec![],
        })
        .expect("create keyless table");

    let mut tx = engine.begin();
    let sp0 = tx.savepoint();
    // Keep payload below the 4 KiB out-of-row blob threshold so writes stay inline in the
    // overlay and trigger `spill_with_savepoints` past `write_set_spill_bytes = 64 KiB`.
    let big = "x".repeat(3 * 1024);
    let id = tx.insert(t, Row::new(vec![Value::text(&big)])).unwrap();
    tx.delete(t, id).unwrap();
    // Overlay is now empty, so `sp1` is pinned_to_spill while `undo` still holds the big
    // insert+delete entries.
    let sp1 = tx.savepoint();
    let _small = tx.insert(t, Row::new(vec![Value::text("keep")])).unwrap();
    let sp2 = tx.savepoint();
    // Trigger `spill_with_savepoints` with inline writes under `sp2`.
    for _ in 0..30 {
        tx.insert(t, Row::new(vec![Value::text(&big)])).unwrap();
    }
    assert!(
        tx.state.overlay.is_spilled(),
        "expected write overlay to have spilled"
    );
    // After spill, the cancelled 3 KiB `prev: Some(Insert(big))` between sp0 and sp1 must be
    // stripped so `undo` only holds post-spill `Write { prev: None }` entries (< 2 KiB).
    assert!(
        tx.state.undo_bytes < 2 * 1024,
        "pinned savepoint spill must strip cancelled Write entries: len={}, undo_bytes={}",
        tx.state.undo.len(),
        tx.state.undo_bytes
    );
    tx.rollback_to(sp2);
    assert_eq!(tx.scan(t).unwrap().len(), 1);
    tx.rollback_to(sp1);
    assert_eq!(tx.scan(t).unwrap().len(), 0);
    tx.rollback_to(sp0);
    assert_eq!(tx.scan(t).unwrap().len(), 0);
}

#[test]
fn savepoint_key_ref_promotes_overflow_and_tracks_exact_bytes() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(rizzdb_log::SimVfs::new(0));
    let cfg = EngineConfig {
        write_set_spill_bytes: 64 << 10,
        ..EngineConfig::default()
    };
    let engine = Engine::create(vfs, cfg).expect("create");
    let (parent, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("kr_parent"),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            }],
            primary_key: vec![ColumnId::new(0)],
        })
        .expect("create parent");
    let pk_id = rizzdb_core::IndexId::new(0);

    // 1. Under an active savepoint, > 4,096 distinct key_refs must promote to
    // `key_ref_overflow`, stripping exact entries and `UndoEntry::KeyRefAdded` records.
    let mut tx = engine.begin();
    let sp = tx.savepoint();
    for i in 0..4_100u32 {
        let s = format!("k{i:06}");
        let k = Key::from_bytes(s.as_bytes());
        tx.record_key_ref(parent, pk_id, k);
    }
    assert!(
        tx.state.key_ref_overflow.contains(&(parent, pk_id)),
        "expected key_ref_overflow promotion under savepoint"
    );
    assert!(tx.state.key_refs.is_empty());
    assert_eq!(tx.state.key_refs_bytes, 0);
    assert_eq!(tx.state.undo_bytes, 0);
    assert!(tx.state.undo.is_empty());
    tx.rollback_to(sp);
    assert!(tx.state.key_ref_overflow.contains(&(parent, pk_id)));

    // 2. Large keys under a savepoint track actual key bytes in both `key_refs_bytes` and
    // `undo_bytes`, and `spill_with_savepoints` preserves `KeyRefAdded` `undo_bytes`.
    let mut tx2 = engine.begin();
    let sp0 = tx2.savepoint();
    let big_k = Key::from_bytes(&vec![b'a'; 4096]);
    let expected_kr_bytes = 64 + 4096;
    tx2.record_key_ref(parent, pk_id, big_k);
    assert_eq!(tx2.state.key_refs_bytes, expected_kr_bytes);
    assert_eq!(tx2.state.undo_bytes, expected_kr_bytes);
    let sp1 = tx2.savepoint();
    let big_val = "v".repeat(3 * 1024);
    for i in 0..30 {
        let row_val = format!("r{i:03}_{big_val}");
        tx2.insert(parent, Row::new(vec![Value::text(&row_val)]))
            .unwrap();
    }
    assert!(tx2.state.overlay.is_spilled());
    assert!(
        tx2.state.undo_bytes >= expected_kr_bytes,
        "spill_with_savepoints must preserve retained KeyRefAdded undo_bytes: {}",
        tx2.state.undo_bytes
    );
    tx2.rollback_to(sp1);
    assert_eq!(tx2.state.key_refs_bytes, expected_kr_bytes);
    assert_eq!(tx2.state.undo_bytes, expected_kr_bytes);
    tx2.rollback_to(sp0);
    assert_eq!(tx2.state.key_refs_bytes, 0);
    assert_eq!(tx2.state.undo_bytes, 0);
}

fn run_prepare_derived_deltas_chunks_and_meters_txn_spill(storage: crate::RowStorage) {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0x7055 + storage as u64));
    // 4 MiB budget -> TxnSpill share (~400 KiB) triggers adaptive chunk halving across 320
    // ~2.4 KiB blob rows while leaving enough Memtable/index headroom for background tasks.
    let mut cfg = EngineConfig {
        row_storage: storage,
        inline_value_threshold: 1024,
        write_set_spill_bytes: 64 << 10,
        ..Default::default()
    };
    cfg.lsm.memory_budget = 4 << 20;
    let engine = Engine::create(vfs, cfg).expect("create engine");

    let (t, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "meta".to_owned(),
                    data_type: DataType::Json,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .expect("create table");
    engine
        .create_index("docs_cat_bm", t, ColumnId::new(1))
        .expect("create bitmap index");
    engine
        .create_fulltext_index("docs_fts", t, vec![ColumnId::new(2)])
        .expect("create fulltext index");
    engine
        .create_json_bitmap_index("docs_meta_jbm", t, ColumnId::new(3))
        .expect("create json bitmap index");

    // Seed 320 rows (> DERIVED_PREIMAGE_SUB_BATCH = 256) with out-of-row blobs on `body`.
    let pad_old = "alpha ".repeat(200); // ~1.2 KiB > inline_value_threshold (1 KiB)
    let mut init = engine.begin();
    for i in 0..320_i64 {
        let doc =
            rizzdb_core::Json::parse(&format!(r#"{{"tier":{}}}"#, i % 4)).expect("parse json");
        init.insert(
            t,
            Row::new(vec![
                Value::Int64(i),
                Value::text(if i % 2 == 0 { "even" } else { "odd" }),
                Value::text(&format!("doc{i} {pad_old}")),
                Value::Json(doc),
            ]),
        )
        .expect("seed insert");
    }
    init.commit().expect("seed commit").expect("seed committed");
    assert_eq!(
        engine
            .memory_manager()
            .used(rizzdb_core::MemoryClass::TxnSpill),
        0
    );

    // 1. Multi-chunk UPDATE + DELETE across 320 rows (> 256 sub-batch) succeeds under bounded
    //    MemoryClass::TxnSpill and releases all TxnSpill reservations after commit.
    let pad_new = "omega ".repeat(200);
    let mut tx = engine.begin();
    for i in 0..320_i64 {
        let (rid, _) = tx
            .get_by_pk(t, &[Value::Int64(i)])
            .expect("lookup pk")
            .expect("row present");
        if i < 200 {
            let doc = rizzdb_core::Json::parse(r#"{"tier":9}"#).expect("parse json");
            tx.update(
                t,
                rid,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text("updated"),
                    Value::text(&format!("doc{i} {pad_new}")),
                    Value::Json(doc),
                ]),
            )
            .expect("update row");
        } else {
            tx.delete(t, rid).expect("delete row");
        }
    }
    tx.commit().expect("dml commit").expect("dml committed");
    assert_eq!(
        engine
            .memory_manager()
            .used(rizzdb_core::MemoryClass::TxnSpill),
        0
    );

    // Verify surviving and deleted rows after chunked prepare.
    let ro = engine.begin_read_only();
    for i in 0..320_i64 {
        let got = ro.get_by_pk(t, &[Value::Int64(i)]).expect("verify pk");
        if i < 200 {
            let (_, row) = got.unwrap_or_else(|| panic!("row {i} missing"));
            assert_eq!(row.get(ColumnId::new(1)), Some(&Value::text("updated")));
        } else {
            assert!(got.is_none(), "row {i} should be deleted");
        }
    }
    drop(ro);

    // 2. Pin almost all of MemoryClass::TxnSpill so resolving a single ~22.5 KiB blob preimage
    //    in `delete_preimages` (bitmap-indexed `cat` column) AND resolving a single ~22.5 KiB
    //    blob in `resolved_owned` (FTS-indexed `body` column on UPDATE) both fail cleanly with
    //    `MemoryBudgetExceeded` (zero leak, row intact) and succeed once budget is freed.
    let huge_cat = "bigcat_".repeat(3200); // ~22.4 KiB blob on bitmap-indexed `cat`
    let huge_body = "bigtoken ".repeat(2500); // ~22.5 KiB blob on FTS-indexed `body`
    let mut seed_big = engine.begin();
    let doc = rizzdb_core::Json::parse(r#"{"tier":1}"#).expect("parse json");
    seed_big
        .insert(
            t,
            Row::new(vec![
                Value::Int64(999),
                Value::text(&huge_cat),
                Value::text("short body"),
                Value::Json(doc),
            ]),
        )
        .expect("insert big row");
    seed_big
        .commit()
        .expect("big seed commit")
        .expect("big seed committed");

    let mm = engine.memory_manager();
    let share = mm.share(rizzdb_core::MemoryClass::TxnSpill);
    let pin_bytes = share.saturating_sub(4 * 1024);

    // 2a. `delete_preimages` blob resolution hits TxnSpill refusal before WAL commit.
    let mut del_tx = engine.begin();
    let (big_rid, _) = del_tx
        .get_by_pk(t, &[Value::Int64(999)])
        .expect("lookup big row")
        .expect("big row exists");
    del_tx.delete(t, big_rid).expect("stage delete");
    let already = mm.used(rizzdb_core::MemoryClass::TxnSpill);
    let pin = mm
        .try_reserve(
            rizzdb_core::MemoryClass::TxnSpill,
            pin_bytes.saturating_sub(already),
        )
        .expect("reserve TxnSpill pin");

    let commit_err = del_tx
        .commit()
        .expect_err("single delete_preimage blob > remaining TxnSpill must fail commit");
    assert!(
        matches!(commit_err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded on delete_preimages ({storage:?}), got {commit_err:?}"
    );
    assert_eq!(
        mm.used(rizzdb_core::MemoryClass::TxnSpill),
        pin.bytes(),
        "failed delete_preimages prepare leaked TxnSpill bytes on {storage:?}"
    );
    drop(pin);
    assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);

    // 2b. `resolved_owned` UPDATE blob resolution hits TxnSpill refusal before WAL commit.
    let mut upd_tx = engine.begin();
    let (rid_upd, _) = upd_tx
        .get_by_pk(t, &[Value::Int64(999)])
        .expect("lookup row 999")
        .expect("row 999 must remain intact after failed delete commit");
    let doc2 = rizzdb_core::Json::parse(r#"{"tier":2}"#).expect("parse json");
    upd_tx
        .update(
            t,
            rid_upd,
            Row::new(vec![
                Value::Int64(999),
                Value::text("smallcat"),
                Value::text(&huge_body),
                Value::Json(doc2),
            ]),
        )
        .expect("stage update");
    let already_upd = mm.used(rizzdb_core::MemoryClass::TxnSpill);
    let pin_upd = mm
        .try_reserve(
            rizzdb_core::MemoryClass::TxnSpill,
            pin_bytes.saturating_sub(already_upd),
        )
        .expect("reserve TxnSpill pin for update");
    let upd_err = upd_tx
        .commit()
        .expect_err("single UPDATE blob > remaining TxnSpill must fail commit");
    assert!(
        matches!(upd_err, Error::MemoryBudgetExceeded { .. }),
        "expected MemoryBudgetExceeded on resolved_owned UPDATE ({storage:?}), got {upd_err:?}"
    );
    assert_eq!(
        mm.used(rizzdb_core::MemoryClass::TxnSpill),
        pin_upd.bytes(),
        "failed UPDATE prepare leaked TxnSpill bytes on {storage:?}"
    );
    drop(pin_upd);
    assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);

    // Row 999 must still exist intact; retrying the delete with free budget succeeds.
    let mut retry_tx = engine.begin();
    let (rid_retry, _) = retry_tx
        .get_by_pk(t, &[Value::Int64(999)])
        .expect("lookup row 999 for retry")
        .expect("row 999 must remain intact after failed update commit");
    retry_tx.delete(t, rid_retry).expect("stage retry delete");
    retry_tx
        .commit()
        .expect("retry delete commit")
        .expect("retry delete committed");
    assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);
    let ro2 = engine.begin_read_only();
    assert!(
        ro2.get_by_pk(t, &[Value::Int64(999)])
            .expect("verify deleted")
            .is_none()
    );
}

#[test]
fn prepare_derived_deltas_chunks_and_meters_txn_spill_row() {
    run_prepare_derived_deltas_chunks_and_meters_txn_spill(crate::RowStorage::Lsm);
}

#[test]
fn prepare_derived_deltas_chunks_and_meters_txn_spill_column() {
    run_prepare_derived_deltas_chunks_and_meters_txn_spill(crate::RowStorage::Column);
}
