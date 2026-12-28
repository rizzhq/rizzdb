//! Deep seed-driven SQL differential oracle (`RizzRow` vs. `RizzColumn` vs. `ScanOnlyReader`
//! across memtable, `CHECKPOINT`, `ALTER TABLE ADD/DROP COLUMN`, secondary indexes, and
//! `COMPACT TABLE`) and adversarial never-panics / budget-enforcement sweeps.

#[path = "../sql_oracle_harness/mod.rs"]
mod sql_oracle_harness;

#[test]
fn randomized_sql_differential_matches_scan_oracle() {
    // Fixed regression seeds + fresh randomized seeds (`RIZZDB_SEED` reproduces any single failure).
    rizzdb_seed::for_fixed_and_random_seeds(rizzdb_seed::fixed_seeds(6, 0x517E_D1FF), 8, |seed| {
        sql_oracle_harness::run_differential_seed(seed, 18);
    });
}

#[test]
fn wide_table_sql_differential_past_rank_and_chunk_boundaries() {
    // Fixed regression seed + randomized seed crossing >512 RANK_SLOTS and >4,096 chunk boundaries.
    rizzdb_seed::for_fixed_and_random_seeds([0x517E_4096u64], 1, |seed| {
        sql_oracle_harness::run_wide_table_differential_seed(seed);
    });
}

#[test]
fn adversarial_sql_never_panics_or_escapes_budgets() {
    rizzdb_seed::for_fixed_and_random_seeds(rizzdb_seed::fixed_seeds(4, 0xBAD5_0000), 6, |seed| {
        sql_oracle_harness::run_adversarial_never_panics_seed(seed, 350);
    });
}
