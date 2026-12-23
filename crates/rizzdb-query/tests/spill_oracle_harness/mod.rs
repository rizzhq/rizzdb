//! Seeded spill-equivalence & `MemoryManager` differential oracle (`ADR-0080`, `ADR-0088`,
//! `ADR-0089`).
//!
//! Runs randomized SQL queries exercising every spilling operator in `rizzdb-exec` — external
//! merge sort (`ORDER BY`), partitioned/sorted `GROUP BY`, partitioned `DISTINCT`, partitioned
//! `UNION`, and 2-way/3-way Grace hash `JOIN` (`INNER` / `LEFT`) over wide rows and out-of-row
//! `.blb` values — twice:
//!
//! 1. With a generous `MemoryManager`-backed `QueryMemoryPool` (verifying `spill_bytes == 0`).
//! 2. With a tight `MemoryManager`-backed `QueryMemoryPool` forcing spill.
//!
//! Asserts exact result-set equality (including `NULL` ordering, `DECIMAL` scale, and
//! deterministic tie-breaking), zero leaked `query-spill-*` temporary files on `SimVfs`, and zero
//! leaked `QueryMemoryPool` / `MemoryManager` (`MemoryClass::Query`) reservations after normal
//! completion, mid-stream cancellation, and runtime errors.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use rizzdb_core::profile::{Counter, capture};
use rizzdb_core::{MemoryClass, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_query::{QueryMemoryPool, Statement, StreamItem, execute_sql, prepare_sql};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

#[derive(Clone, Copy, Debug)]
pub struct SpillScale {
    pub main_rows: usize,
    pub right_rows: usize,
    pub third_rows: usize,
    pub blob_bytes: usize,
    pub tight_pool_bytes: usize,
    pub query_count: usize,
}

#[allow(dead_code)]
impl SpillScale {
    /// Fast deterministic CI smoke (`< 2 s` debug per storage) that still spills every operator
    /// family.
    pub const SMOKE: Self = Self {
        main_rows: 480,
        right_rows: 280,
        third_rows: 80,
        blob_bytes: 640,
        tight_pool_bytes: 256 * 1024,
        query_count: 15,
    };

    /// Deeper differential sweep for `tests/diff/` and `[profile.differentials]`.
    pub const DIFF: Self = Self {
        main_rows: 2_800,
        right_rows: 1_600,
        third_rows: 400,
        blob_bytes: 320,
        tight_pool_bytes: 448 * 1024,
        query_count: 26,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpFamily {
    OrderBy,
    GroupBy,
    Distinct,
    Union,
    SetOp,
    Join2Way,
    RightFullJoin,
    Join3Way,
    Window,
    WithRecursive,
    Correlated,
    StringAggDistinct,
    Combined,
}

struct GeneratedQuery {
    family: OpFamily,
    ordered: bool,
    sql: String,
}

struct ExecOutcome {
    rows: Vec<Vec<Value>>,
    spill_bytes: u64,
    spill_files: u64,
}

fn assert_no_leaks(
    vfs: &SimVfs,
    engine: &Engine,
    pool: &Arc<QueryMemoryPool>,
    seed: u64,
    label: &str,
) {
    assert_eq!(
        pool.used(),
        0,
        "seed={seed}: QueryMemoryPool leaked {} bytes after {label}",
        pool.used()
    );
    let mgr_query = engine.memory_manager().used(MemoryClass::Query);
    assert_eq!(
        mgr_query, 0,
        "seed={seed}: MemoryManager(Query) leaked {mgr_query} bytes after {label}"
    );
    let leftover: Vec<String> = vfs
        .list()
        .expect("vfs list")
        .into_iter()
        .filter(|name| rizzdb_log::checkpoint::is_query_spill_name(name))
        .collect();
    assert!(
        leftover.is_empty(),
        "seed={seed}: leftover query spill files after {label}: {leftover:?}"
    );
}

fn stream_query(engine: &Engine, pool: &Arc<QueryMemoryPool>, sql: &str, seed: u64) -> ExecOutcome {
    let prep =
        prepare_sql(sql).unwrap_or_else(|e| panic!("seed={seed}: prepare failed for `{sql}`: {e}"));
    let st = Arc::new(Statement::new().metered(Some(pool)));
    let ro = engine.begin_read_only();
    let mut rows = Vec::new();
    let (res, prof) = capture(|| {
        st.run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if let StreamItem::Batch(batch) = item {
                    for i in 0..batch.len() {
                        rows.push(batch.columns().iter().map(|c| c.get(i)).collect());
                    }
                }
                Ok(())
            })
        })
    });
    drop(ro);
    res.unwrap_or_else(|e| panic!("seed={seed}: stream failed for `{sql}`: {e}"));
    ExecOutcome {
        rows,
        spill_bytes: prof.counter(Counter::SpillBytes),
        spill_files: prof.counter(Counter::SpillFiles),
    }
}

fn insert_chunked(engine: &Engine, table: &str, vals: &[String]) {
    for chunk in vals.chunks(250) {
        execute_sql(
            engine,
            &format!("INSERT INTO {table} VALUES {}", chunk.join(", ")),
        )
        .expect("chunked insert");
    }
}

fn cmp_value_strict(a: &Value, b: &Value) -> std::cmp::Ordering {
    match a.cmp(b) {
        std::cmp::Ordering::Equal => match (a, b) {
            (Value::Decimal(x), Value::Decimal(y)) => x.scale().cmp(&y.scale()),
            _ => std::cmp::Ordering::Equal,
        },
        ord => ord,
    }
}

fn cmp_row_strict(a: &[Value], b: &[Value]) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| {
        for (va, vb) in a.iter().zip(b.iter()) {
            let ord = cmp_value_strict(va, vb);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    })
}

fn assert_results_equal(
    seed: u64,
    storage: RowStorage,
    sql: &str,
    ordered: bool,
    generous: &mut [Vec<Value>],
    tight: &mut [Vec<Value>],
) {
    assert_eq!(
        tight.len(),
        generous.len(),
        "seed={seed} ({storage:?}): row count mismatch on `{sql}` (in-memory={}, spilled={})",
        generous.len(),
        tight.len()
    );
    if !ordered {
        generous.sort_by(|a, b| cmp_row_strict(a, b));
        tight.sort_by(|a, b| cmp_row_strict(a, b));
    }
    for (idx, (g, t)) in generous.iter().zip(tight.iter()).enumerate() {
        assert_eq!(
            cmp_row_strict(t, g),
            std::cmp::Ordering::Equal,
            "seed={seed} ({storage:?}): row {idx} mismatch (ordered={ordered}, value or DECIMAL scale) on `{sql}`:\n  in-memory={g:?}\n  spilled  ={t:?}"
        );
    }
}

fn make_blob_text(rng: &mut StdRng, prefix: &str, idx: usize, len: usize) -> String {
    const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut s = format!("{prefix}-{idx:05}-");
    let c1 = ALPHA[rng.random_range(0..ALPHA.len())] as char;
    let c2 = ALPHA[rng.random_range(0..ALPHA.len())] as char;
    while s.len() < len {
        s.push(c1);
        s.push(c2);
    }
    s.truncate(len);
    s
}

fn build_dataset(
    seed: u64,
    storage: RowStorage,
    scale: SpillScale,
) -> (Arc<SimVfs>, Engine, StdRng) {
    let mut rng = StdRng::seed_from_u64(seed ^ 0x5B11_1E00);
    let vfs = Arc::new(SimVfs::new(seed));
    let mut cfg = EngineConfig {
        row_storage: storage,
        // Low threshold so wide TEXT/BYTEA payloads are genuinely stored out-of-row in `.blb`.
        inline_value_threshold: 128,
        // Keep individual scan batches small so tight query pools exercise multi-run /
        // multi-partition spilling without failing on a single oversized scan chunk.
        stream_batch_rows: 128,
        ..EngineConfig::default()
    };
    cfg.durable.preallocate = false;
    let engine = Engine::create(vfs.clone(), cfg).expect("create engine");

    execute_sql(
        &engine,
        "CREATE TABLE t_main (id INT PRIMARY KEY, grp INT, tag TEXT, amt DECIMAL(12, 2), body TEXT, raw BYTEA, flag BOOL)",
    )
    .expect("create t_main");
    execute_sql(
        &engine,
        "CREATE TABLE t_right (id INT PRIMARY KEY, k INT, label TEXT, weight DECIMAL(10, 2), payload TEXT)",
    )
    .expect("create t_right");
    execute_sql(
        &engine,
        "CREATE TABLE t_third (id INT PRIMARY KEY, k INT, note TEXT)",
    )
    .expect("create t_third");

    let key_domain = (scale.main_rows / 4).max(32) as i64;
    let null_mod = rng.random_range(7..=15) as usize;
    let skew_hot_key = rng.random_range(1..=5) as i64;

    let mut main_vals = Vec::with_capacity(scale.main_rows);
    for i in 0..scale.main_rows {
        let grp_sql = if i % null_mod == 0 {
            "NULL".to_owned()
        } else if i % 41 == 0 {
            skew_hot_key.to_string()
        } else {
            rng.random_range(0..key_domain).to_string()
        };
        let tag_sql = if i % (null_mod + 2) == 0 {
            "NULL".to_owned()
        } else {
            format!("'tag-{:04}'", rng.random_range(0..key_domain))
        };
        let amt_sql = if i % 13 == 0 {
            "NULL".to_owned()
        } else {
            let cents: i64 = rng.random_range(-50_000..=50_000);
            let sign = if cents < 0 { "-" } else { "" };
            let abs = cents.unsigned_abs();
            format!("DECIMAL '{sign}{}.{:02}'", abs / 100, abs % 100)
        };
        let body_sql = if i % 19 == 0 {
            "NULL".to_owned()
        } else {
            format!("'{}'", make_blob_text(&mut rng, "mb", i, scale.blob_bytes))
        };
        let raw_hex = format!(
            "{:08x}{}",
            i as u32,
            "ab".repeat((scale.blob_bytes / 2).max(90))
        );
        let flag_sql = match i % 5 {
            0 => "NULL",
            1 | 2 => "TRUE",
            _ => "FALSE",
        };
        main_vals.push(format!(
            "({i}, {grp_sql}, {tag_sql}, {amt_sql}, {body_sql}, '\\x{raw_hex}'::bytea, {flag_sql})"
        ));
    }
    insert_chunked(&engine, "t_main", &main_vals);

    let mut right_vals = Vec::with_capacity(scale.right_rows);
    for i in 0..scale.right_rows {
        let k_sql = if i % 9 == 0 {
            "NULL".to_owned()
        } else if i % 37 == 0 {
            skew_hot_key.to_string()
        } else {
            rng.random_range(0..(key_domain + 20)).to_string()
        };
        let label_sql = if i % 11 == 0 {
            "NULL".to_owned()
        } else {
            format!("'tag-{:04}'", rng.random_range(0..key_domain))
        };
        let weight_cents: i64 = rng.random_range(-20_000..=20_000);
        let sign = if weight_cents < 0 { "-" } else { "" };
        let abs = weight_cents.unsigned_abs();
        let weight_sql = format!("DECIMAL '{sign}{}.{:02}'", abs / 100, abs % 100);
        let payload = make_blob_text(&mut rng, "rb", i, scale.blob_bytes);
        right_vals.push(format!(
            "({i}, {k_sql}, {label_sql}, {weight_sql}, '{payload}')"
        ));
    }
    insert_chunked(&engine, "t_right", &right_vals);

    let mut third_vals = Vec::with_capacity(scale.third_rows);
    for i in 0..scale.third_rows {
        let k_sql = if i % 8 == 0 {
            "NULL".to_owned()
        } else {
            rng.random_range(0..key_domain).to_string()
        };
        let note = make_blob_text(&mut rng, "tb", i, scale.blob_bytes);
        third_vals.push(format!("({i}, {k_sql}, '{note}')"));
    }
    insert_chunked(&engine, "t_third", &third_vals);

    // Checkpoint so flushed runs + `.blb` out-of-row blob files are exercised on reads.
    engine.checkpoint().expect("checkpoint dataset");
    let has_blob_files = vfs
        .list()
        .expect("vfs list")
        .iter()
        .any(|name| name.ends_with(".blb"));
    assert!(
        has_blob_files,
        "seed={seed} ({storage:?}): expected `.blb` out-of-row files after checkpoint"
    );

    (vfs, engine, rng)
}

fn generate_queries(rng: &mut StdRng, count: usize) -> Vec<GeneratedQuery> {
    // Baseline queries guaranteeing every spilling operator family runs at least once per seed.
    let mut queries = vec![
        GeneratedQuery {
            family: OpFamily::OrderBy,
            ordered: true,
            sql: "SELECT id, grp, amt, length(body), octet_length(raw), body FROM t_main ORDER BY amt DESC NULLS FIRST, body ASC NULLS LAST, id ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::GroupBy,
            ordered: false,
            sql: "SELECT body, grp, COUNT(*), COUNT(DISTINCT tag), SUM(amt), AVG(amt), MIN(amt), MAX(amt) FROM t_main GROUP BY body, grp".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Distinct,
            ordered: false,
            sql: "SELECT DISTINCT grp, tag, amt, body FROM t_main".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Union,
            ordered: false,
            sql: "SELECT grp, tag, amt, body FROM t_main UNION SELECT k, label, weight, payload FROM t_right".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Join2Way,
            ordered: false,
            sql: "SELECT l.id, r.id, l.amt, r.weight, l.body, r.payload FROM t_main l INNER JOIN t_right r ON l.grp = r.k".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Join2Way,
            ordered: false,
            sql: "SELECT l.id, r.id, l.amt, r.weight, l.body, r.payload FROM t_main l LEFT JOIN t_right r ON l.grp = r.k".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Join3Way,
            ordered: true,
            sql: "SELECT l.grp, COUNT(*), SUM(l.amt), MIN(m.note) FROM t_main l INNER JOIN t_right r ON l.grp = r.k LEFT JOIN t_third m ON r.k = m.k GROUP BY l.grp ORDER BY l.grp ASC NULLS LAST".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Combined,
            ordered: true,
            sql: "SELECT DISTINCT l.grp, l.amt, l.body FROM t_main l LEFT JOIN t_right r ON l.grp = r.k ORDER BY l.amt ASC NULLS LAST, l.body DESC NULLS FIRST, l.grp ASC NULLS LAST LIMIT 120 OFFSET 15".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Window,
            ordered: true,
            sql: "SELECT id, grp, body, ROW_NUMBER() OVER (ORDER BY body DESC NULLS LAST, id ASC) AS rn, SUM(amt) OVER (ORDER BY body DESC NULLS LAST, id ASC ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING) AS win_sum FROM t_main ORDER BY id ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Window,
            ordered: true,
            sql: "SELECT id, grp, body, AVG(amt) OVER (PARTITION BY grp ORDER BY amt ASC NULLS FIRST, id ASC) AS grp_avg FROM t_main ORDER BY id ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::WithRecursive,
            ordered: true,
            sql: "WITH RECURSIVE r(n, payload) AS (SELECT 1, body FROM t_main WHERE id = 1 UNION ALL SELECT n + 1, payload FROM r WHERE n < 450) SELECT n, length(payload) FROM r ORDER BY n ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::SetOp,
            ordered: false,
            sql: "SELECT grp, tag, body FROM t_main INTERSECT SELECT k, label, payload FROM t_right".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::SetOp,
            ordered: false,
            sql: "SELECT grp, tag, body FROM t_main EXCEPT SELECT k, label, payload FROM t_right".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::RightFullJoin,
            ordered: false,
            sql: "SELECT l.id, r.id, l.body, r.payload FROM t_main l FULL OUTER JOIN t_right r ON l.grp = r.k".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::Correlated,
            ordered: true,
            sql: "SELECT l.id, l.grp, (SELECT COUNT(*) FROM t_right r WHERE r.k = l.grp) AS match_cnt, length(l.body) FROM t_main l ORDER BY l.body DESC NULLS LAST, l.id ASC".to_owned(),
        },
        GeneratedQuery {
            family: OpFamily::StringAggDistinct,
            ordered: false,
            sql: "SELECT grp, STRING_AGG(DISTINCT body, '|' ORDER BY body) FROM t_main GROUP BY grp".to_owned(),
        },
    ];

    let order_cols = ["grp", "tag", "amt", "body", "flag"];
    let dirs = ["ASC", "DESC"];
    let nulls = ["NULLS FIRST", "NULLS LAST"];

    while queries.len() < count {
        match rng.random_range(0..7) {
            0 => {
                let c1 = order_cols[rng.random_range(0..order_cols.len())];
                let c2 = order_cols[rng.random_range(0..order_cols.len())];
                let d1 = dirs[rng.random_range(0..2)];
                let d2 = dirs[rng.random_range(0..2)];
                let n1 = nulls[rng.random_range(0..2)];
                let n2 = nulls[rng.random_range(0..2)];
                let limit = if rng.random_bool(0.5) {
                    format!(
                        " LIMIT {} OFFSET {}",
                        rng.random_range(20..250),
                        rng.random_range(0..80)
                    )
                } else {
                    String::new()
                };
                queries.push(GeneratedQuery {
                    family: OpFamily::OrderBy,
                    ordered: true,
                    sql: format!(
                        "SELECT id, grp, tag, amt, body, raw FROM t_main ORDER BY {c1} {d1} {n1}, {c2} {d2} {n2}, id ASC{limit}"
                    ),
                });
            }
            1 => {
                let having = if rng.random_bool(0.5) {
                    " HAVING COUNT(*) >= 1"
                } else {
                    ""
                };
                queries.push(GeneratedQuery {
                    family: OpFamily::GroupBy,
                    ordered: false,
                    sql: format!(
                        "SELECT body, flag, COUNT(*), SUM(amt), AVG(amt), MIN(tag), MAX(tag) FROM t_main GROUP BY body, flag{having}"
                    ),
                });
            }
            2 => {
                queries.push(GeneratedQuery {
                    family: OpFamily::Distinct,
                    ordered: false,
                    sql: "SELECT DISTINCT body, raw, flag FROM t_main".to_owned(),
                });
            }
            3 => {
                let union_kw = if rng.random_bool(0.5) {
                    "UNION"
                } else {
                    "UNION ALL"
                };
                queries.push(GeneratedQuery {
                    family: OpFamily::Union,
                    ordered: false,
                    sql: format!(
                        "SELECT grp, body FROM t_main {union_kw} SELECT k, payload FROM t_right UNION SELECT k, note FROM t_third"
                    ),
                });
            }
            4 => {
                let join_kw = if rng.random_bool(0.5) {
                    "INNER JOIN"
                } else {
                    "LEFT JOIN"
                };
                let d = dirs[rng.random_range(0..2)];
                let n = nulls[rng.random_range(0..2)];
                queries.push(GeneratedQuery {
                    family: OpFamily::Join2Way,
                    ordered: true,
                    sql: format!(
                        "SELECT l.id, r.id, l.amt, r.weight, l.body FROM t_main l {join_kw} t_right r ON l.grp = r.k AND l.tag = r.label ORDER BY l.amt {d} {n}, l.id ASC, r.id ASC NULLS LAST"
                    ),
                });
            }
            5 => {
                queries.push(GeneratedQuery {
                    family: OpFamily::Join3Way,
                    ordered: false,
                    sql: "SELECT l.id, r.id, m.id, l.body, m.note FROM t_main l INNER JOIN t_right r ON l.grp = r.k INNER JOIN t_third m ON r.k = m.k".to_owned(),
                });
            }
            _ => {
                queries.push(GeneratedQuery {
                    family: OpFamily::Combined,
                    ordered: true,
                    sql: "SELECT l.body, COUNT(*), SUM(l.amt) FROM t_main l LEFT JOIN t_right r ON l.grp = r.k GROUP BY l.body ORDER BY l.body DESC NULLS FIRST LIMIT 100".to_owned(),
                });
            }
        }
    }

    queries
}

fn verify_cancel_and_error_cleanup(
    vfs: &SimVfs,
    engine: &Engine,
    generous_pool: &Arc<QueryMemoryPool>,
    tight_pool: &Arc<QueryMemoryPool>,
    seed: u64,
) {
    // 1. Mid-stream cancellation of a spilling sort releases all MemoryManager bytes and spill files.
    let cancel = Arc::new(AtomicBool::new(false));
    let st = Arc::new(
        Statement::new()
            .metered(Some(tight_pool))
            .with_cancel_flag(cancel.clone()),
    );
    let prep = prepare_sql("SELECT id, body, raw FROM t_main ORDER BY body DESC, id ASC").unwrap();
    let ro = engine.begin_read_only();
    let err = st
        .run(&ro, || {
            prep.stream_query(&ro, &[], |item| {
                if matches!(item, StreamItem::Batch(_)) {
                    cancel.store(true, Ordering::Relaxed);
                }
                Ok(())
            })
        })
        .unwrap_err();
    drop(ro);
    assert!(
        err.to_string().to_lowercase().contains("cancel"),
        "seed={seed}: expected cancel error, got {err:?}"
    );
    assert_no_leaks(vfs, engine, tight_pool, seed, "cancelled spilling sort");

    // 2. Runtime error (division by zero) during a spilling ORDER BY / JOIN cleans up cleanly.
    let st_err = Arc::new(Statement::new().metered(Some(tight_pool)));
    let err_prep = prepare_sql(
        "SELECT l.id, 1 / (l.id - l.id), l.body, r.payload FROM t_main l INNER JOIN t_right r ON l.grp = r.k ORDER BY l.body DESC",
    )
    .unwrap();
    let ro2 = engine.begin_read_only();
    let run_res = st_err.run(&ro2, || err_prep.stream_query(&ro2, &[], |_| Ok(())));
    drop(ro2);
    assert!(
        run_res.is_err(),
        "seed={seed}: expected division-by-zero error on spilling join+sort"
    );
    assert_no_leaks(vfs, engine, tight_pool, seed, "errored spilling join+sort");

    // 3. Live Reservation retention: while consuming an in-memory window stream, `generous_pool.used()`
    //    must remain > 0 across batches (proving `PartitionOut::InMem` retains its `Reservation`
    //    until the iterator finishes) and drop to 0 once the stream completes.
    let st_live = Arc::new(Statement::new().metered(Some(generous_pool)));
    let win_prep = prepare_sql(
        "SELECT id, body, SUM(amt) OVER (ORDER BY body DESC NULLS LAST, id ASC) FROM t_main",
    )
    .unwrap();
    let ro3 = engine.begin_read_only();
    let mut saw_live_reservation = false;
    st_live
        .run(&ro3, || {
            win_prep.stream_query(&ro3, &[], |item| {
                if matches!(item, StreamItem::Batch(_)) && generous_pool.used() > 0 {
                    saw_live_reservation = true;
                }
                Ok(())
            })
        })
        .expect("live reservation window query");
    drop(ro3);
    assert!(
        saw_live_reservation,
        "seed={seed}: expected live QueryMemoryPool reservation (> 0 bytes) during window stream"
    );
    assert_no_leaks(
        vfs,
        engine,
        generous_pool,
        seed,
        "live reservation window stream",
    );
}

/// Runs one seeded spill-equivalence and `MemoryManager` differential pass on `storage`.
pub fn run_spill_equivalence_seed(seed: u64, storage: RowStorage, scale: SpillScale) {
    let (vfs, engine, mut rng) = build_dataset(seed, storage, scale);
    let mgr = engine.memory_manager();
    let generous_pool = QueryMemoryPool::with_manager(256 << 20, mgr.clone());
    let tight_pool = QueryMemoryPool::with_manager(scale.tight_pool_bytes, mgr);

    let queries = generate_queries(&mut rng, scale.query_count);
    let mut spilled_families = std::collections::BTreeSet::new();

    for q in &queries {
        let mut gen_out = stream_query(&engine, &generous_pool, &q.sql, seed);
        assert_eq!(
            gen_out.spill_bytes, 0,
            "seed={seed} ({storage:?}): generous 256 MiB pool unexpectedly spilled on `{}`",
            q.sql
        );
        assert_no_leaks(&vfs, &engine, &generous_pool, seed, &q.sql);

        let mut tight_out = stream_query(&engine, &tight_pool, &q.sql, seed);
        assert_no_leaks(&vfs, &engine, &tight_pool, seed, &q.sql);

        assert_results_equal(
            seed,
            storage,
            &q.sql,
            q.ordered,
            &mut gen_out.rows,
            &mut tight_out.rows,
        );

        if tight_out.spill_bytes > 0 && tight_out.spill_files > 0 {
            spilled_families.insert(format!("{:?}", q.family));
        }
    }

    for required in [
        "OrderBy",
        "GroupBy",
        "Distinct",
        "Union",
        "SetOp",
        "Join2Way",
        "RightFullJoin",
        "Window",
        "WithRecursive",
    ] {
        assert!(
            spilled_families.contains(required),
            "seed={seed} ({storage:?}): tight pool ({} B) failed to force spill for operator family `{required}` (spilled={spilled_families:?})",
            scale.tight_pool_bytes
        );
    }

    verify_cancel_and_error_cleanup(&vfs, &engine, &generous_pool, &tight_pool, seed);
}
