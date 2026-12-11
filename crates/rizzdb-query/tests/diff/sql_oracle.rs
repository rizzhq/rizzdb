//! Deep seed-driven SQL differential oracle (`RizzRow` vs. `RizzColumn` vs. `ScanOnlyReader` vs.
//! SQLite 3 across memtable, `CHECKPOINT`, `ALTER TABLE ADD/DROP COLUMN`, secondary indexes, and
//! `COMPACT TABLE`) and adversarial never-panics / budget-enforcement sweeps.

#[path = "../sql_oracle_harness/mod.rs"]
mod sql_oracle_harness;

#[test]
fn randomized_sql_differential_matches_sqlite_and_scan_oracle() {
    let mut sqlite = sql_oracle_harness::SqliteOracle::spawn();
    // Fixed regression seeds covering all 10 portable + 9 typed-extension templates across phases.
    rizzdb_seed::for_seeds(rizzdb_seed::fixed_seeds(6, 0x517E_D1FF), |seed| {
        sql_oracle_harness::run_differential_seed(seed, 18, &mut sqlite);
    });
    // Fresh randomized seeds per run (`RIZZDB_SEED` reproduces any single failure).
    rizzdb_seed::for_each_seed(8, |seed| {
        sql_oracle_harness::run_differential_seed(seed, 18, &mut sqlite);
    });
}

#[test]
fn wide_table_sql_differential_past_rank_and_chunk_boundaries() {
    let mut sqlite = sql_oracle_harness::SqliteOracle::spawn();
    // Fixed regression seed + randomized seed crossing >512 RANK_SLOTS and >4,096 chunk boundaries.
    rizzdb_seed::for_seeds([0x517E_4096u64], |seed| {
        sql_oracle_harness::run_wide_table_differential_seed(seed, &mut sqlite);
    });
    rizzdb_seed::for_each_seed(1, |seed| {
        sql_oracle_harness::run_wide_table_differential_seed(seed, &mut sqlite);
    });
}

#[test]
fn adversarial_sql_never_panics_or_escapes_budgets() {
    rizzdb_seed::for_seeds(rizzdb_seed::fixed_seeds(4, 0xBAD5_0000), |seed| {
        sql_oracle_harness::run_adversarial_never_panics_seed(seed, 350);
    });
    rizzdb_seed::for_each_seed(6, |seed| {
        sql_oracle_harness::run_adversarial_never_panics_seed(seed, 350);
    });
}
