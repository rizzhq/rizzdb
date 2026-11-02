//! Seeds for randomized tests (ADR 0011).
//!
//! `NEXDB_SEED` is always the seed of **one** history. Without it, a run picks a random master
//! seed and history `i` uses `splitmix64(master ^ i)`. A failing history prints its own seed.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use proptest::test_runner::{Config, RngSeed};

/// Environment variable holding a seed to reproduce.
pub const SEED_VAR: &str = "NEXDB_SEED";

/// SplitMix64 mixing function.
pub fn splitmix64(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The seed from `NEXDB_SEED`, if set. Accepts decimal or `0x`-prefixed hex.
///
/// # Panics
///
/// Panics if the variable is set but not a valid seed.
pub fn env_seed() -> Option<u64> {
    let raw = std::env::var(SEED_VAR).ok()?;
    let parsed = match raw.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => raw.parse(),
    };
    Some(parsed.unwrap_or_else(|_| panic!("{SEED_VAR}={raw:?} is not a u64")))
}

/// Seeds for `count` histories: just the `NEXDB_SEED` one if set, otherwise derived from a
/// random master seed.
pub fn history_seeds(count: usize) -> Vec<u64> {
    if let Some(seed) = env_seed() {
        return vec![seed];
    }
    // The master seed is printed with every failure; OS randomness is the point here.
    #[allow(clippy::disallowed_methods)]
    let master: u64 = rand::random();
    (0..count as u64).map(|i| splitmix64(master ^ i)).collect()
}

/// Runs `f` for each seed of [`history_seeds`]. On a panic, prints how to reproduce the
/// failing seed and re-raises the panic.
pub fn for_each_seed(count: usize, mut f: impl FnMut(u64)) {
    for seed in history_seeds(count) {
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| f(seed))) {
            let test = std::thread::current().name().unwrap_or("<test>").to_owned();
            eprintln!("failing seed={seed} reproduce: {SEED_VAR}={seed} cargo nextest run {test}");
            resume_unwind(panic);
        }
    }
}

/// A proptest configuration seeded from `NEXDB_SEED` when it is set.
pub fn proptest_config() -> Config {
    let mut config = Config::default();
    if let Some(seed) = env_seed() {
        config.rng_seed = RngSeed::Fixed(seed);
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix_is_deterministic_and_mixes() {
        assert_eq!(splitmix64(0), splitmix64(0));
        assert_ne!(splitmix64(0), splitmix64(1));
        assert_eq!(splitmix64(0), 0xe220_a839_7b1d_cdaf);
    }
}
