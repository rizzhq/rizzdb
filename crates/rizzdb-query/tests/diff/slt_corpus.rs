//! Extended `sqllogictest`-style randomized `random/expr`, `random/groupby`, and
//! `random/aggregates` differential sweep across `Reference`, `Lsm`, and `Column` storage.

use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{SqlResult, execute_sql};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

struct Lcg(u64);

impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }
}

fn query_rows(engine: &Engine, sql: &str) -> Vec<Vec<Value>> {
    match execute_sql(engine, sql).unwrap_or_else(|e| panic!("SQL failed: {sql}\nerr: {e}")) {
        SqlResult::Query(rs) => rs.to_rows(),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

#[test]
fn slt_random_expr_groupby_aggregates_match_across_all_storages() {
    let seed: u64 = std::env::var("RIZZDB_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2026_1212);
    let mut rng = Lcg(seed);

    let engines: Vec<(RowStorage, Engine)> =
        [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column]
            .into_iter()
            .enumerate()
            .map(|(i, storage)| {
                let engine = Engine::create(
                    Arc::new(SimVfs::new(seed + i as u64)),
                    EngineConfig {
                        row_storage: storage,
                        ..Default::default()
                    },
                )
                .unwrap();
                execute_sql(
                    &engine,
                    "CREATE TABLE slt_rand (
                        id BIGINT PRIMARY KEY,
                        grp TEXT,
                        a BIGINT,
                        b BIGINT,
                        amt NUMERIC(10, 2),
                        flag BOOLEAN
                    )",
                )
                .unwrap();
                execute_sql(
                    &engine,
                    "CREATE INDEX idx_sr_a ON slt_rand USING ORDERED (a ASC, id ASC)",
                )
                .unwrap();
                assert!(
                    engine
                        .settle(std::time::Duration::from_secs(30))
                        .expect("settle index")
                );
                (storage, engine)
            })
            .collect();

    let grps = ["'alpha'", "'beta'", "'gamma'", "NULL"];
    let ints = ["NULL", "-10", "-1", "0", "1", "5", "10", "25"];
    let amts = ["NULL", "-5.25", "0.00", "2.50", "10.00", "33.33"];
    let flags = ["NULL", "true", "false"];

    for id in 1..=60 {
        let g = *rng.choose(&grps);
        let a = *rng.choose(&ints);
        let b = *rng.choose(&ints);
        let amt = *rng.choose(&amts);
        let fl = *rng.choose(&flags);
        let ins = format!("INSERT INTO slt_rand VALUES ({id}, {g}, {a}, {b}, {amt}, {fl})");
        for (_, eng) in &engines {
            execute_sql(eng, &ins).unwrap();
        }
    }

    let atoms = [
        "a > 0",
        "a <= 10",
        "a IS NULL",
        "a IS DISTINCT FROM 5",
        "a IN (0, 5, 10, NULL)",
        "a NOT IN (1, 25)",
        "b BETWEEN -1 AND 10",
        "amt >= 0.00",
        "flag IS TRUE",
        "flag IS UNKNOWN",
        "grp = 'alpha'",
        "COALESCE(a, 0) + COALESCE(b, 0) > 4",
    ];

    // 1. random/expr differential sweep (40 queries across Reference == Lsm == Column).
    for q_idx in 0..40 {
        let p1 = *rng.choose(&atoms);
        let p2 = *rng.choose(&atoms);
        let op = *rng.choose(&["AND", "OR"]);
        let sql = format!(
            "SELECT id, COALESCE(a, 0) * 2 + COALESCE(b, 0) AS calc, \
             CASE WHEN {p1} THEN 1 WHEN {p2} THEN 2 ELSE 0 END AS bucket \
             FROM slt_rand WHERE ({p1}) {op} ({p2}) \
             ORDER BY calc DESC, id ASC"
        );
        let expected = query_rows(&engines[0].1, &sql);
        for (st, eng) in &engines[1..] {
            let got = query_rows(eng, &sql);
            assert_eq!(
                got, expected,
                "seed={seed} random/expr #{q_idx} mismatch on {st:?}: {sql}"
            );
        }
    }

    // 2. random/groupby + random/aggregates differential sweep (30 queries across 3 storages).
    let havings = [
        "COUNT(*) >= 2",
        "COUNT(a) > 1",
        "SUM(a) > 0",
        "AVG(amt) >= 0.00",
        "MIN(b) IS NOT NULL",
    ];
    for q_idx in 0..30 {
        let p = *rng.choose(&atoms);
        let h = *rng.choose(&havings);
        let sql = format!(
            "SELECT grp, COUNT(*), COUNT(DISTINCT a), SUM(a), AVG(amt), MIN(b), MAX(b) \
             FROM slt_rand WHERE {p} \
             GROUP BY grp HAVING {h} \
             ORDER BY grp ASC NULLS LAST"
        );
        let expected = query_rows(&engines[0].1, &sql);
        for (st, eng) in &engines[1..] {
            let got = query_rows(eng, &sql);
            assert_eq!(
                got, expected,
                "seed={seed} random/groupby #{q_idx} mismatch on {st:?}: {sql}"
            );
        }
    }
}
