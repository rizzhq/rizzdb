//! Shared parameterized conformance suite for [`SegmentFamily`], [`DerivedIndexStore`], and
//! [`BlockCacheAdapter`] (`SegmentCache`) across `BitmapFamily`, `JsonBitmapFamily`, and
//! `FtsFamily` (`docs/internals/indexes-and-segments.md`, `ADR-0119`).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, IndexDef, IndexId, IndexKind, Json, MemoryClass, MemoryManager,
    Row, RowId, TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::verify_segment_envelope;
use rizzdb_log::files::FileId;
use rizzdb_log::{FilePool, SimVfs};
use rizzdb_lsm::BlockCache;
use rizzdb_seg::{
    BlockCacheAdapter, DerivedIndexStore, MaintainOutcome, SegWriteOp, SegmentFamily,
    SegmentedIndexStore,
};

use crate::bitmap_segments::BitmapFamily;
use crate::fts::FtsFamily;
use crate::json_bitmap::JsonBitmapFamily;
use crate::{Engine, EngineConfig, Maintenance};

fn sample_table_def() -> TableDef {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    TableDef {
        id: TableId::new(1),
        name: rizzdb_core::ObjectName::in_public("items"),
        columns: vec![
            col("id", DataType::Int64),
            col("cat", DataType::Text),
            col("body", DataType::Text),
            col("meta", DataType::Json),
        ],
        primary_key: Vec::new(),
        primary_key_index: None,
        storage: rizzdb_core::TableStorage::default(),
        evolution: rizzdb_core::Evolution::default(),
        constraints: rizzdb_core::TableConstraints::default(),
    }
}

fn sample_row(id: i64, cat: &str, body: &str, tag: &str) -> Row {
    Row::new(vec![
        Value::Int64(id),
        Value::text(cat),
        Value::text(body),
        Value::Json(Json::parse(&format!(r#"{{"tag":"{tag}"}}"#)).unwrap()),
    ])
}

fn verify_segment_family_and_store_contract<F: SegmentFamily>(
    family_name: &str,
    matching_def: IndexDef,
    other_def: IndexDef,
    table_def: &TableDef,
    untouched_col: ColumnId,
    touched_col: ColumnId,
) {
    // 1. `spec_from_def` matches own kind, rejects foreign kinds, and exposes indexed columns.
    let spec = F::spec_from_def(&matching_def, table_def)
        .unwrap_or_else(|| panic!("{family_name}: spec_from_def returned None for matching def"));
    assert!(
        F::spec_from_def(&other_def, table_def).is_none(),
        "{family_name}: spec_from_def must return None for foreign IndexDef"
    );
    let cols = F::indexed_columns(&matching_def, &spec);
    assert!(
        !cols.is_empty(),
        "{family_name}: indexed_columns must be non-empty"
    );
    assert!(
        cols.contains(&touched_col),
        "{family_name}: indexed_columns must contain touched column"
    );

    // 2. `prepare_index_ops` handles Cancelled, untouched Patch, Insert, Update, and Delete.
    let row_a = sample_row(1, "alpha", "hello world", "t1");
    let row_b = sample_row(1, "beta", "goodbye moon", "t2");
    let mut proj_cols = cols.clone();
    proj_cols.sort();
    proj_cols.dedup();
    let old_vals: Vec<Value> = proj_cols
        .iter()
        .map(|&c| row_a.slot(table_def, c).clone())
        .collect();
    let mut old_by_row = BTreeMap::new();
    old_by_row.insert(RowId::new(1), old_vals);

    let (noop_changes, _) = F::prepare_index_ops(
        &matching_def,
        &spec,
        table_def,
        &[
            (RowId::new(1), SegWriteOp::Cancelled),
            (RowId::new(1), SegWriteOp::Patch(&row_b, &[untouched_col])),
        ],
        &proj_cols,
        &old_by_row,
    );
    assert!(
        noop_changes.is_empty(),
        "{family_name}: Cancelled and untouched Patch must emit zero changes"
    );

    let (insert_changes, _) = F::prepare_index_ops(
        &matching_def,
        &spec,
        table_def,
        &[(RowId::new(1), SegWriteOp::Insert(&row_a))],
        &proj_cols,
        &BTreeMap::new(),
    );
    assert_eq!(
        insert_changes.len(),
        1,
        "{family_name}: Insert must emit 1 RowChange"
    );

    let (same_update_changes, _) = F::prepare_index_ops(
        &matching_def,
        &spec,
        table_def,
        &[(RowId::new(1), SegWriteOp::Update(&row_a))],
        &proj_cols,
        &old_by_row,
    );
    assert!(
        same_update_changes.is_empty(),
        "{family_name}: unchanged Update must emit 0 RowChanges"
    );

    let (touched_patch_changes, _) = F::prepare_index_ops(
        &matching_def,
        &spec,
        table_def,
        &[(RowId::new(1), SegWriteOp::Patch(&row_b, &[touched_col]))],
        &proj_cols,
        &old_by_row,
    );
    assert_eq!(
        touched_patch_changes.len(),
        1,
        "{family_name}: touched Patch must emit 1 RowChange"
    );

    let (changed_update_changes, _) = F::prepare_index_ops(
        &matching_def,
        &spec,
        table_def,
        &[(RowId::new(1), SegWriteOp::Update(&row_b))],
        &proj_cols,
        &old_by_row,
    );
    assert_eq!(
        changed_update_changes.len(),
        1,
        "{family_name}: changed Update must emit 1 RowChange"
    );

    let (delete_changes, _) = F::prepare_index_ops(
        &matching_def,
        &spec,
        table_def,
        &[(RowId::new(1), SegWriteOp::Delete)],
        &proj_cols,
        &old_by_row,
    );
    assert_eq!(
        delete_changes.len(),
        1,
        "{family_name}: Delete must emit 1 RowChange"
    );

    let new_vals: Vec<Value> = proj_cols
        .iter()
        .map(|&c| row_b.slot(table_def, c).clone())
        .collect();
    assert!(
        F::extract_recovery_change(&matching_def, &spec, RowId::new(1), &proj_cols, None, None)
            .is_none(),
        "{family_name}: extract_recovery_change(None, None) must return None"
    );
    assert!(
        F::extract_recovery_change(
            &matching_def,
            &spec,
            RowId::new(1),
            &proj_cols,
            None,
            Some(&new_vals)
        )
        .is_some(),
        "{family_name}: extract_recovery_change insert must return Some"
    );
    assert!(
        F::extract_recovery_change(
            &matching_def,
            &spec,
            RowId::new(1),
            &proj_cols,
            Some(&old_by_row[&RowId::new(1)]),
            Some(&old_by_row[&RowId::new(1)])
        )
        .is_none(),
        "{family_name}: extract_recovery_change unchanged update must return None"
    );
    assert!(
        F::extract_recovery_change(
            &matching_def,
            &spec,
            RowId::new(1),
            &proj_cols,
            Some(&old_by_row[&RowId::new(1)]),
            None
        )
        .is_some(),
        "{family_name}: extract_recovery_change delete must return Some"
    );

    // 3. `SegmentedIndexStore<F>` as `DerivedIndexStore`: register, apply, non-inverted
    //    prune_horizon, flush, maintain, manifest envelope verification, and clean drop accounting.
    let vfs = Arc::new(SimVfs::new(
        0x5E6_7000u64 + u64::from(matching_def.id.get()),
    ));
    let cfg = EngineConfig {
        maintenance: Maintenance::Manual,
        ..EngineConfig::default()
    };
    let engine = Engine::create(vfs.clone(), cfg).expect("bootstrap engine");
    let lsm_env = &engine.inner.lsm_env;
    let manifest = &engine.inner.checkpoint.manifest;

    let cache: Arc<dyn SegmentCache> = Arc::new(BlockCacheAdapter::new(
        Arc::clone(&lsm_env.cache),
        Arc::clone(lsm_env.files.pool()),
        Arc::clone(&lsm_env.memory),
    ));
    let slot = lsm_env.memory.slot(MemoryClass::IndexDelta);
    let store = SegmentedIndexStore::<F>::new(Arc::clone(&cache), 1, slot);
    let derived: &dyn DerivedIndexStore = &store;

    assert!(!derived.contains(matching_def.id));
    let live = store.register_live(
        matching_def.clone(),
        spec.clone(),
        None,
        Vec::new(),
        F::empty_delta(&spec),
        Timestamp::new(1),
        Timestamp::new(1),
        Timestamp::new(1),
    );
    assert!(derived.contains(matching_def.id));

    // Apply commit at ts=5 and verify lower <= upper even when horizon >> upper!
    let mut prepared = rizzdb_seg::PreparedSegCommit::<F>::default();
    prepared.prepared_indexes.insert(matching_def.id);
    store.prepare_table_with_preimages(
        std::slice::from_ref(&live),
        &[
            (RowId::new(1), SegWriteOp::Insert(&row_a)),
            (RowId::new(2), SegWriteOp::Insert(&row_b)),
        ],
        table_def,
        &proj_cols,
        &BTreeMap::new(),
        &mut prepared,
    );
    let (_retired, _froze) = store.apply_prepared(Timestamp::new(5), prepared);
    assert!(
        derived.largest_delta_index(false).is_some(),
        "{family_name}: non-empty active delta must be reported by largest_delta_index"
    );
    assert!(
        derived.freeze_active_for_budget(matching_def.id),
        "{family_name}: freeze_active_for_budget must freeze non-empty active delta"
    );

    // Advance horizon far beyond upper=5: `lower` must stay clamped <= `upper`!
    derived.prune_horizon(Timestamp::new(500));
    let (lower, upper, ..) = live.status();
    assert!(
        lower <= upper,
        "{family_name}: prune_horizon inverted SnapshotInterval ({} > {})",
        lower.get(),
        upper.get()
    );

    // Maintain flushes frozen delta to `.seg` and updates manifest.
    let out = derived
        .maintain_live_by_id(
            matching_def.id,
            vfs.as_ref(),
            manifest,
            lsm_env,
            Timestamp::new(500),
        )
        .unwrap();
    assert_eq!(
        out,
        MaintainOutcome::Progressed,
        "{family_name}: maintain_live_by_id should flush frozen delta"
    );
    let (lower_after, upper_after, ..) = live.status();
    assert!(
        lower_after <= upper_after,
        "{family_name}: post-flush lower ({}) > upper ({})",
        lower_after.get(),
        upper_after.get()
    );

    // Drain remaining merge/GC-unblock steps to idle in <= 3 iterations (0 pending retries).
    let mut converged = false;
    for _ in 0..3 {
        let (progressed, pending) = derived
            .maintain_live_all(vfs.as_ref(), manifest, lsm_env, Timestamp::new(500))
            .unwrap();
        assert!(pending.is_empty(), "{family_name}: unexpected PendingRetry");
        if !progressed {
            converged = true;
            break;
        }
    }
    assert!(
        converged,
        "{family_name}: maintain_live_all did not converge to Idle"
    );

    // Verify flushed `.seg` in manifest passes envelope verification.
    {
        let m = manifest.lock();
        let entry = m
            .current()
            .index_segments
            .get(&matching_def.id)
            .expect("flushed segment registered in manifest");
        assert_eq!(entry.family, F::FAMILY);
        for seg_ref in entry.segments() {
            assert!(seg_ref.min_ts <= seg_ref.max_ts);
            verify_segment_envelope(vfs.as_ref(), seg_ref, F::FAMILY, cache.as_ref()).unwrap();
        }
    }

    // Drop and remove index, then verify memory accounting returns to 0.
    derived.mark_dropped(matching_def.id);
    derived.remove_index(matching_def.id, Some(vfs.as_ref()));
    assert!(!derived.contains(matching_def.id));
    assert_eq!(
        derived.memory_bytes(),
        0,
        "{family_name}: removed index must release all IndexDelta accounting"
    );

    // 4. `PendingRetry` state reports `MaintainOutcome::NeedsRetry`, surfaces in
    //    `maintain_live_all`'s pending ID list, and caps `cap_gc_horizon` at
    //    `stale_manifest_replay_from` across `PendingRetry`, `ActiveScan` retry, and repeated
    //    `park_pending_retry` until `finish_building` clears it (`ADR-0083`, `docs/internals/indexes-and-segments.md`).
    let retry_id = IndexId::new(matching_def.id.get() + 100);
    let mut retry_def = matching_def.clone();
    retry_def.id = retry_id;
    let retry_live = store.register_pending_retry_with_manifest(
        retry_def,
        spec.clone(),
        Timestamp::new(5),
        Some(Timestamp::new(5)),
    );
    assert_eq!(
        derived.cap_gc_horizon(matching_def.table, Timestamp::new(100)),
        (Timestamp::new(5), false),
        "{family_name}: PendingRetry with stale manifest must cap GC horizon without needs_flush"
    );
    assert_eq!(
        derived
            .maintain_live_by_id(retry_id, vfs.as_ref(), manifest, lsm_env, Timestamp::new(5))
            .unwrap(),
        MaintainOutcome::NeedsRetry,
        "{family_name}: PendingRetry must return MaintainOutcome::NeedsRetry"
    );
    let (_prog, pending) = derived
        .maintain_live_all(vfs.as_ref(), manifest, lsm_env, Timestamp::new(5))
        .unwrap();
    assert_eq!(
        pending,
        vec![retry_id],
        "{family_name}: maintain_live_all must report PendingRetry id"
    );
    // Simulate `retry_pending_seg_build` promoting `PendingRetry` -> `ActiveScan` at a higher ts.
    {
        let mut st = retry_live.state.lock();
        st.replay_from = Timestamp::new(50);
        st.build_state = rizzdb_seg::BuildState::ActiveScan {
            scan_ts: Timestamp::new(50),
            staged_deltas: Vec::new(),
        };
    }
    assert_eq!(
        derived.cap_gc_horizon(matching_def.table, Timestamp::new(100)),
        (Timestamp::new(5), false),
        "{family_name}: ActiveScan retry must keep capping GC horizon at stale_manifest_replay_from"
    );
    // Repeated failure back to `PendingRetry` must still preserve the stale manifest cap.
    store.park_pending_retry(&retry_live, vfs.as_ref(), None);
    assert_eq!(
        derived.cap_gc_horizon(matching_def.table, Timestamp::new(100)),
        (Timestamp::new(5), false),
        "{family_name}: park_pending_retry must preserve stale_manifest_replay_from cap"
    );
    // Completing the build clears `stale_manifest_replay_from` and switches to normal live capping.
    store.finish_building(&retry_live, None, Vec::new(), Timestamp::new(50));
    assert_eq!(
        derived.cap_gc_horizon(matching_def.table, Timestamp::new(100)),
        (Timestamp::new(50), true),
        "{family_name}: finish_building must clear stale_manifest_replay_from and resume live watermark"
    );
    derived.remove_index(retry_id, Some(vfs.as_ref()));

    // A fresh `CREATE INDEX` (`register_building`, no stale manifest entry) must not pin GC.
    let table_id = matching_def.table;
    let fresh_id = IndexId::new(matching_def.id.get() + 200);
    let mut fresh_def = matching_def;
    fresh_def.id = fresh_id;
    let _fresh_live = store.register_building(fresh_def, spec, Timestamp::new(5));
    assert_eq!(
        derived.cap_gc_horizon(table_id, Timestamp::new(100)),
        (Timestamp::new(100), false),
        "{family_name}: brand-new ActiveScan without stale manifest must not pin GC horizon"
    );
    derived.remove_index(fresh_id, Some(vfs.as_ref()));
}

#[test]
fn segment_family_and_derived_store_conformance_all_families() {
    let tdef = sample_table_def();
    let bm_def = IndexDef::bitmap(IndexId::new(1), "idx_cat", tdef.id, ColumnId::new(1));
    let jbm_def = IndexDef {
        id: IndexId::new(2),
        name: "idx_meta".to_owned(),
        table: tdef.id,
        kind: IndexKind::JsonBitmap {
            column: ColumnId::new(3),
        },
    };
    let fts_def = IndexDef {
        id: IndexId::new(3),
        name: "idx_body_fts".to_owned(),
        table: tdef.id,
        kind: IndexKind::Fulltext {
            columns: vec![ColumnId::new(1), ColumnId::new(2)],
        },
    };

    // BitmapFamily (SegmentedIndexStore<BitmapFamily> as DerivedIndexStore)
    verify_segment_family_and_store_contract::<BitmapFamily>(
        "BitmapFamily",
        bm_def.clone(),
        jbm_def.clone(),
        &tdef,
        ColumnId::new(2),
        ColumnId::new(1),
    );

    // JsonBitmapFamily (SegmentedIndexStore<JsonBitmapFamily> as DerivedIndexStore)
    verify_segment_family_and_store_contract::<JsonBitmapFamily>(
        "JsonBitmapFamily",
        jbm_def.clone(),
        fts_def.clone(),
        &tdef,
        ColumnId::new(2),
        ColumnId::new(3),
    );

    // FtsFamily (SegmentedIndexStore<FtsFamily> as DerivedIndexStore)
    verify_segment_family_and_store_contract::<FtsFamily>(
        "FtsFamily",
        fts_def,
        bm_def,
        &tdef,
        ColumnId::new(3),
        ColumnId::new(2),
    );
}

#[test]
fn block_cache_adapter_evict_all_of_file_targets_single_file() {
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0xBCAC_0001));
    let memory = MemoryManager::new(16 * 1024 * 1024);
    let cache = Arc::new(BlockCache::new(
        4 * 1024 * 1024,
        memory.slot(MemoryClass::Cache),
    ));
    let pool = Arc::new(FilePool::new(vfs, 16));
    let adapter = BlockCacheAdapter::new(cache, pool, memory);

    adapter.insert_any(FileId(10), 0, 1, Arc::new(100u64), 128);
    adapter.insert_any(FileId(10), 4096, 2, Arc::new(200u64), 128);
    adapter.insert_any(FileId(20), 0, 1, Arc::new(300u64), 128);

    assert!(adapter.get_any(FileId(10), 0, 1).is_some());
    assert!(adapter.get_any(FileId(10), 4096, 2).is_some());
    assert!(adapter.get_any(FileId(20), 0, 1).is_some());

    // `evict_all_of_file` removes every entry of FileId(10) while keeping FileId(20).
    adapter.evict_all_of_file(FileId(10));
    assert!(adapter.get_any(FileId(10), 0, 1).is_none());
    assert!(adapter.get_any(FileId(10), 4096, 2).is_none());
    assert!(
        adapter.get_any(FileId(20), 0, 1).is_some(),
        "BlockCacheAdapter::evict_all_of_file(10) must not evict FileId(20)"
    );

    // `evict_file` removes listed key of FileId(20).
    adapter.evict_file(FileId(20), &[(0, 1)]);
    assert!(adapter.get_any(FileId(20), 0, 1).is_none());
    assert!(adapter.file_pool().is_some());
}
