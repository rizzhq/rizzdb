//! Fast `[profile.ci]` smoke tests for Pebble-style configuration-permutation metamorphic storage
//! verification (`ADR-0011`).

#[path = "../metamorphic_harness/mod.rs"]
mod metamorphic_harness;

#[test]
fn metamorphic_config_permutation_smoke_with_crash() {
    rizzdb_seed::for_seeds([0xAE7A_0001u64], |seed| {
        metamorphic_harness::run_metamorphic_seed(seed, 40, 3, true);
    });
}

#[test]
fn metamorphic_config_permutation_smoke_sync_and_async() {
    rizzdb_seed::for_seeds([0xAE7A_0002u64], |seed| {
        metamorphic_harness::run_metamorphic_seed(seed, 40, 3, false);
    });
}
