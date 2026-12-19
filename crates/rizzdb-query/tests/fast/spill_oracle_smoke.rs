//! Fast `[profile.ci]` smoke check for the spill-equivalence & `MemoryManager` differential oracle
//! (`ADR-0080`, `ADR-0088`, `ADR-0089`).

#[path = "../spill_oracle_harness/mod.rs"]
mod spill_oracle_harness;

use rizzdb_txn::RowStorage;

#[test]
fn spill_equivalence_and_memory_manager_smoke_row() {
    rizzdb_seed::for_seeds([0x5B11_0001u64], |seed| {
        spill_oracle_harness::run_spill_equivalence_seed(
            seed,
            RowStorage::Lsm,
            spill_oracle_harness::SpillScale::SMOKE,
        );
    });
}

#[test]
fn spill_equivalence_and_memory_manager_smoke_column() {
    rizzdb_seed::for_seeds([0x5B11_C010u64], |seed| {
        spill_oracle_harness::run_spill_equivalence_seed(
            seed,
            RowStorage::Column,
            spill_oracle_harness::SpillScale::SMOKE,
        );
    });
}
