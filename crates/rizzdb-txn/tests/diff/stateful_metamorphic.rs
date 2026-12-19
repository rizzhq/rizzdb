//! Deep seeded Pebble-style configuration-permutation metamorphic storage sweeps (`tests/diff/`
//! and `[profile.differentials]`).

#[path = "../metamorphic_harness/mod.rs"]
mod metamorphic_harness;

#[test]
fn metamorphic_config_permutations_match_across_crash_sequences() {
    rizzdb_seed::for_seeds(rizzdb_seed::fixed_seeds(4, 0xAE7A_C000), |seed| {
        metamorphic_harness::run_metamorphic_seed(seed, 120, 5, true);
    });
    rizzdb_seed::for_each_seed(8, |seed| {
        metamorphic_harness::run_metamorphic_seed(seed, 120, 5, true);
    });
}

#[test]
fn metamorphic_config_permutations_match_across_sync_and_async_modes() {
    rizzdb_seed::for_seeds(rizzdb_seed::fixed_seeds(4, 0xAE7A_A000), |seed| {
        metamorphic_harness::run_metamorphic_seed(seed, 120, 5, false);
    });
    rizzdb_seed::for_each_seed(8, |seed| {
        metamorphic_harness::run_metamorphic_seed(seed, 120, 5, false);
    });
}
