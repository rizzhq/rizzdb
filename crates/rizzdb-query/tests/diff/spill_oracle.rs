//! Deep seed-driven spill-equivalence & `MemoryManager` differential oracle (`tests/diff/` and
//! `[profile.differentials]`).

#[path = "../spill_oracle_harness/mod.rs"]
mod spill_oracle_harness;

use rizzdb_txn::RowStorage;

#[test]
fn spill_equivalence_matches_in_memory_and_leaks_zero_resources() {
    // Fixed regression seeds across Row (LSM) and Column storage.
    rizzdb_seed::for_seeds(rizzdb_seed::fixed_seeds(4, 0x5B11_D1FF), |seed| {
        let storage = if seed % 2 == 0 {
            RowStorage::Lsm
        } else {
            RowStorage::Column
        };
        spill_oracle_harness::run_spill_equivalence_seed(
            seed,
            storage,
            spill_oracle_harness::SpillScale::DIFF,
        );
    });
    // Randomized seeds per run (`RIZZDB_SEED=<seed>` reproduces any failure deterministically).
    rizzdb_seed::for_each_seed(8, |seed| {
        let storage = if seed % 2 == 0 {
            RowStorage::Lsm
        } else {
            RowStorage::Column
        };
        spill_oracle_harness::run_spill_equivalence_seed(
            seed,
            storage,
            spill_oracle_harness::SpillScale::DIFF,
        );
    });
}
