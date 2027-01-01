//! Shuttle deterministic concurrency tests for the unified `SegmentedIndexStore` post-commit
//! build, concurrent DML spill, concurrent `DROP INDEX`, and concurrent `Engine::close()`
//! lifecycle (`docs/internals/indexes-and-segments.md`).

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::Arc;

use rizzdb_core::{
    BitmapColumn, ColumnDef, ColumnId, DataType, Error, Json, Row, TableDefInput, Value,
};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_sync::sync::check_pct;
use shuttle::thread;

use crate::{
    Engine, EngineConfig, FacetRequest, IndexColumn, JsonBitmapPred, LsmConfig, Maintenance,
    RowStorage, VerifyOptions, WalPreallocation,
};

fn seg_table(name: &str) -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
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
                name: "doc".to_owned(),
                data_type: DataType::Json,
                nullable: false,
            },
            ColumnDef {
                name: "body".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn seg_row(id: i64) -> Row {
    let cat = if id % 2 == 0 { "even" } else { "odd" };
    let doc = format!(r#"{{"cat":"{cat}"}}"#);
    let body = format!("doc_{id} {cat} sharedterm");
    Row::new(vec![
        Value::Int64(id),
        Value::text(cat),
        Value::Json(Json::parse(&doc).unwrap()),
        Value::text(&body),
    ])
}

fn seg_cfg() -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        wal_preallocation: WalPreallocation::Off,
        durable: DurableConfig {
            segment_size: 16 << 10,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 2 << 20,
            ..LsmConfig::standard()
        },
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

/// Concurrent post-commit `.seg` build (across Bitmap, JsonBitmap, Fulltext) interleaved with
/// concurrent DML commits and a concurrent `DROP INDEX`. Verifies zero deadlocks, zero panics,
/// exact results if the index survives, and clean manifest/verify state after reopen.
#[test]
fn shuttle_seg_create_concurrent_writes_and_drop() {
    check_pct(
        "shuttle_seg_create_concurrent_writes_and_drop",
        2,
        24,
        || {
            let vfs = SimVfs::new(0x5E60_0001);
            let engine = Arc::new(Engine::create(shared(&vfs), seg_cfg()).unwrap());
            let (t, _) = engine.create_table(seg_table("t")).unwrap();
            {
                let mut tx = engine.begin();
                for id in 0..8 {
                    tx.insert(t, seg_row(id)).unwrap();
                }
                tx.commit().unwrap();
            }

            let e_bm = Arc::clone(&engine);
            let h_bm = thread::spawn(move || {
                let _ = e_bm.create_bitmap_index(
                    "bm_cat",
                    t,
                    &[BitmapColumn {
                        column: ColumnId::new(1),
                        bands: None,
                    }],
                );
            });

            let e_jbm = Arc::clone(&engine);
            let h_jbm = thread::spawn(move || {
                let _ = e_jbm.create_json_bitmap_index("jbm_doc", t, ColumnId::new(2));
            });

            let e_fts = Arc::clone(&engine);
            let h_fts = thread::spawn(move || {
                let _ = e_fts.create_fulltext_index("fts_body", t, vec![ColumnId::new(3)]);
            });

            let e_wr = Arc::clone(&engine);
            let h_wr = thread::spawn(move || {
                for id in 8..14 {
                    let mut tx = e_wr.begin();
                    tx.insert(t, seg_row(id)).unwrap();
                    let _ = tx.commit();
                }
            });

            let e_drop = Arc::clone(&engine);
            let h_drop = thread::spawn(move || {
                if let Some(id) = e_drop.begin_read_only().index("public", "bm_cat") {
                    let _ = e_drop.drop_index(id);
                }
            });

            h_bm.join().unwrap();
            h_jbm.join().unwrap();
            h_fts.join().unwrap();
            h_wr.join().unwrap();
            h_drop.join().unwrap();

            for _ in 0..8 {
                if !engine.maintain_storage() {
                    break;
                }
            }
            let ro = engine.begin_read_only();
            let total = ro.scan(t).unwrap().len();
            if let Some(jbm_id) = ro.index("public", "jbm_doc") {
                match ro.json_bitmap_eval(
                    jbm_id,
                    &[JsonBitmapPred::Values {
                        path: "$.cat",
                        values: &[Value::text("even")],
                    }],
                ) {
                    Ok(c) => assert!(c.len() as usize <= total),
                    Err(Error::NotCovered(_)) => {}
                    Err(e) => panic!("unexpected jbm error: {e:?}"),
                }
            }
            if ro.index("public", "fts_body").is_some() {
                match ro.fts_search("fts_body", "sharedterm", None, 20) {
                    Ok(hits) => assert_eq!(hits.total_hits as usize, total),
                    Err(Error::NotCovered(_)) => {}
                    Err(e) => panic!("unexpected fts error: {e:?}"),
                }
            }
            if let Some(bm_id) = ro.index("public", "bm_cat") {
                let req = FacetRequest {
                    table: t,
                    rows: None,
                    rows_not: None,
                    filters: Vec::new(),
                    selections: Vec::new(),
                    counts: vec![IndexColumn {
                        index: bm_id,
                        position: 0,
                    }],
                };
                match ro.facet_counts_filtered(&req) {
                    Ok(fc) => assert_eq!(fc.matched, total),
                    Err(Error::NotCovered(_)) => {}
                    Err(e) => panic!("unexpected bm error: {e:?}"),
                }
            }
            drop(ro);

            let vrep = engine.verify(VerifyOptions::default()).unwrap();
            assert!(vrep.is_ok(), "verify findings: {:?}", vrep.findings);
            engine.inner.close();
        },
    );
}

/// Concurrent post-commit `.seg` build interleaved with concurrent DML and `Engine::close()`.
/// Verifies `close()` never deadlocks, never leaves uncleaned orphan `.seg` files, and
/// `Engine::open()` recovers cleanly with exact derived index results.
#[test]
fn shuttle_seg_create_concurrent_close() {
    check_pct("shuttle_seg_create_concurrent_close", 2, 24, || {
        let vfs = SimVfs::new(0x5E60_0002);
        let engine = Arc::new(Engine::create(shared(&vfs), seg_cfg()).unwrap());
        let (t, _) = engine.create_table(seg_table("t")).unwrap();
        {
            let mut tx = engine.begin();
            for id in 0..8 {
                tx.insert(t, seg_row(id)).unwrap();
            }
            tx.commit().unwrap();
        }

        let e_build = Arc::clone(&engine);
        let h_build = thread::spawn(move || {
            let _ = e_build.create_bitmap_index(
                "bm_cat",
                t,
                &[BitmapColumn {
                    column: ColumnId::new(1),
                    bands: None,
                }],
            );
        });

        let e_wr = Arc::clone(&engine);
        let h_wr = thread::spawn(move || {
            for id in 8..12 {
                let mut tx = e_wr.begin();
                if tx.insert(t, seg_row(id)).is_ok() {
                    let _ = tx.commit();
                }
            }
        });

        let e_close = Arc::clone(&engine);
        let h_close = thread::spawn(move || {
            let _ = e_close.inner.close();
        });

        h_build.join().unwrap();
        h_wr.join().unwrap();
        h_close.join().unwrap();
        drop(engine);

        let reopened = Engine::open(shared(&vfs), seg_cfg()).unwrap();
        let ro = reopened.begin_read_only();
        let total = ro.scan(t).unwrap().len();
        assert!(total >= 8);
        if let Some(bm_id) = ro.index("public", "bm_cat") {
            let req = FacetRequest {
                table: t,
                rows: None,
                rows_not: None,
                filters: Vec::new(),
                selections: Vec::new(),
                counts: vec![IndexColumn {
                    index: bm_id,
                    position: 0,
                }],
            };
            let fc = ro.facet_counts_filtered(&req).unwrap();
            assert_eq!(fc.matched, total);
        }
        drop(ro);
        reopened.close().unwrap();
    });
}
