//! Seeds for randomized tests (ADR-0011).
//!
//! `RIZZDB_SEED` is always the seed of **one** history. Without it, a run picks a random master
//! seed and history `i` uses `splitmix64(master ^ i)`. A failing history prints its own seed.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use proptest::test_runner::{Config, RngSeed};

/// Environment variable holding a seed to reproduce.
pub const SEED_VAR: &str = "RIZZDB_SEED";

/// Optional cap on the number of random histories returned by [`history_seeds`] (e.g. `1` in
/// the fast push-gate profile while `default` / nightly runs stay uncapped). Ignored when
/// `RIZZDB_SEED` is set.
pub const SEED_CAP_VAR: &str = "RIZZDB_SEED_CAP";

/// SplitMix64 mixing function.
pub fn splitmix64(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn parse_seed(raw: &str) -> u64 {
    let parsed = match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => raw.parse(),
    };
    parsed.unwrap_or_else(|_| panic!("{SEED_VAR}={raw:?} is not a u64"))
}

/// The seed from `RIZZDB_SEED`, if set. Accepts decimal or `0x`/`0X`-prefixed hex.
///
/// # Panics
///
/// Panics if the variable is set but not a valid seed.
pub fn env_seed() -> Option<u64> {
    let raw = std::env::var(SEED_VAR).ok()?;
    Some(parse_seed(&raw))
}

fn env_seed_cap() -> Option<usize> {
    let raw = std::env::var(SEED_CAP_VAR).ok()?;
    let cap: usize = raw
        .parse()
        .unwrap_or_else(|_| panic!("{SEED_CAP_VAR}={raw:?} is not a positive usize"));
    assert!(cap > 0, "{SEED_CAP_VAR} must be >= 1");
    Some(cap)
}

fn capped_count(count: usize, cap: Option<usize>) -> usize {
    match cap {
        Some(c) => count.min(c),
        None => count,
    }
}

/// Deterministic helper behind [`history_seeds`]: returns `[seed]` when `explicit_seed` is
/// `Some(seed)`, ignoring `cap` and `count`, or derives `min(count, cap)` seeds from `master`.
pub fn history_seeds_for(
    count: usize,
    explicit_seed: Option<u64>,
    cap: Option<usize>,
    master: impl FnOnce() -> u64,
) -> Vec<u64> {
    if let Some(seed) = explicit_seed {
        return vec![seed];
    }
    let effective = capped_count(count, cap);
    let m = master();
    (0..effective as u64).map(|i| splitmix64(m ^ i)).collect()
}

/// Seeds for `count` histories: just the `RIZZDB_SEED` one if set, otherwise derived from a
/// random master seed (capped by `RIZZDB_SEED_CAP` when set).
pub fn history_seeds(count: usize) -> Vec<u64> {
    history_seeds_for(count, env_seed(), env_seed_cap(), || {
        // The master seed is printed with every failure; OS randomness is the point here.
        #[allow(clippy::disallowed_methods)]
        rand::random()
    })
}

/// `count` seeds derived from a fixed `master` as [`history_seeds`] derives them from a random
/// one (`splitmix64(master ^ i)`), ignoring `RIZZDB_SEED`: a set that is the same on every run,
/// for assertions about what a set of histories covers.
pub fn fixed_seeds(count: usize, master: u64) -> Vec<u64> {
    (0..count as u64).map(|i| splitmix64(master ^ i)).collect()
}

/// Runs `f` for each seed of [`history_seeds`]. On a panic, prints how to reproduce the
/// failing seed and re-raises the panic.
pub fn for_each_seed(count: usize, f: impl FnMut(u64)) {
    for_seeds(history_seeds(count), f);
}

/// Deterministic seed list behind [`for_fixed_and_random_seeds`]: returns `[seed]` when
/// `explicit_seed` is set (skipping `fixed` so single-seed reproduction runs immediately), or
/// `fixed` followed by `min(random_count, cap)` random seeds from `master`.
pub fn fixed_and_random_seeds_for(
    fixed: impl IntoIterator<Item = u64>,
    random_count: usize,
    explicit_seed: Option<u64>,
    cap: Option<usize>,
    master: impl FnOnce() -> u64,
) -> Vec<u64> {
    if let Some(seed) = explicit_seed {
        return vec![seed];
    }
    let mut seeds: Vec<u64> = fixed.into_iter().collect();
    seeds.extend(history_seeds_for(random_count, None, cap, master));
    seeds
}

/// Runs `fixed` regression seeds followed by `random_count` fresh histories from [`history_seeds`],
/// unless `RIZZDB_SEED` is set — in which case only the single `RIZZDB_SEED` runs so reproducing
/// a failure skips fixed-seed overhead.
pub fn for_fixed_and_random_seeds(
    fixed: impl IntoIterator<Item = u64>,
    random_count: usize,
    f: impl FnMut(u64),
) {
    let seeds = fixed_and_random_seeds_for(fixed, random_count, env_seed(), env_seed_cap(), || {
        #[allow(clippy::disallowed_methods)]
        rand::random()
    });
    for_seeds(seeds, f);
}

/// Environment variable overriding the per-seed slow-history warning threshold in seconds
/// (floating-point allowed, default `5.0`; `0` or negative disables slow-seed logging).
pub const SLOW_SEED_SECS_VAR: &str = "RIZZDB_SLOW_SEED_SECS";

fn slow_seed_threshold() -> Option<std::time::Duration> {
    match std::env::var(SLOW_SEED_SECS_VAR).ok() {
        Some(raw) => {
            let secs: f64 = raw
                .parse()
                .unwrap_or_else(|_| panic!("{SLOW_SEED_SECS_VAR}={raw:?} is not a valid f64"));
            (secs > 0.0).then(|| std::time::Duration::from_secs_f64(secs))
        }
        None => Some(std::time::Duration::from_secs(5)),
    }
}

/// Runs `f` for each of `seeds` (including a [`fixed_seeds`] set). On a panic, prints how to
/// reproduce the failing seed (`RIZZDB_SEED=<seed> cargo nextest run <test>`) and re-raises the
/// panic. If a single seed runs at or above the slow-history threshold (`5 s` by default, or
/// [`SLOW_SEED_SECS_VAR`]), prints its seed and elapsed wall time so long-running histories
/// remain reproducible even when they pass.
pub fn for_seeds(seeds: impl IntoIterator<Item = u64>, f: impl FnMut(u64)) {
    for_seeds_reproducing(seeds, nextest_command, f);
}

/// The default reproduce command of [`for_seeds`]: `cargo nextest run <test>`.
pub fn nextest_command(test: &str) -> String {
    format!("cargo nextest run {test}")
}

/// The reproduce command of a test compiled only under `--cfg shuttle` in `crate_name`'s
/// library tests: `cargo nextest` cannot run it without the cfg.
pub fn shuttle_command(crate_name: &str, test: &str) -> String {
    let test = test.rsplit("::").next().unwrap_or(test);
    format!(
        "RUSTFLAGS=\"--cfg shuttle\" CARGO_TARGET_DIR=target/shuttle cargo test -p {crate_name} \
         --release --lib {test}"
    )
}

/// The reproduce line printed for a failing or slow `seed` of `test`.
fn reproduce_line(seed: u64, test: &str, command: &impl Fn(&str) -> String) -> String {
    format!("{SEED_VAR}={seed} {}", command(test))
}

/// [`for_seeds`] for tests that a plain `cargo nextest run` does not reproduce (a test behind
/// `--cfg shuttle` or `--cfg loom`, a release-profile test): `command` maps the running test's
/// name to the command that runs it, printed after `RIZZDB_SEED=<seed>`.
#[allow(clippy::disallowed_methods)] // wall-clock diagnostic for slow test seeds (ADR-0011)
pub fn for_seeds_reproducing(
    seeds: impl IntoIterator<Item = u64>,
    command: impl Fn(&str) -> String,
    mut f: impl FnMut(u64),
) {
    let slow = slow_seed_threshold();
    for seed in seeds {
        let started = std::time::Instant::now();
        match catch_unwind(AssertUnwindSafe(|| f(seed))) {
            Ok(()) => {
                let elapsed = started.elapsed();
                if slow.is_some_and(|limit| elapsed >= limit) {
                    let test = std::thread::current().name().unwrap_or("<test>").to_owned();
                    eprintln!(
                        "slow seed={seed} ({elapsed:.2?}) reproduce: {}",
                        reproduce_line(seed, &test, &command)
                    );
                }
            }
            Err(panic) => {
                let test = std::thread::current().name().unwrap_or("<test>").to_owned();
                eprintln!(
                    "failing seed={seed} reproduce: {}",
                    reproduce_line(seed, &test, &command)
                );
                resume_unwind(panic);
            }
        }
    }
}

/// A proptest configuration seeded from `RIZZDB_SEED` when it is set.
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
    fn reproduce_lines_run_the_failing_seed() {
        assert_eq!(
            reproduce_line(7, "fast::t", &nextest_command),
            "RIZZDB_SEED=7 cargo nextest run fast::t"
        );
        assert_eq!(
            reproduce_line(7, "sim_history_tests::shuttle_t", &|t: &str| {
                shuttle_command("rizzdb-txn", t)
            }),
            "RIZZDB_SEED=7 RUSTFLAGS=\"--cfg shuttle\" CARGO_TARGET_DIR=target/shuttle cargo test \
             -p rizzdb-txn --release --lib shuttle_t"
        );
    }

    #[test]
    fn fixed_seeds_ignore_the_master_of_a_run() {
        assert_eq!(fixed_seeds(3, 7), fixed_seeds(3, 7));
        assert_eq!(fixed_seeds(3, 7)[2], splitmix64(7 ^ 2));
        assert_ne!(fixed_seeds(3, 7), fixed_seeds(3, 8));
    }

    #[test]
    fn splitmix_is_deterministic_and_mixes() {
        assert_eq!(splitmix64(0), splitmix64(0));
        assert_ne!(splitmix64(0), splitmix64(1));
        assert_eq!(splitmix64(0), 0xe220_a839_7b1d_cdaf);
    }

    #[test]
    fn seed_cap_bounds_history_count_without_inflating_zero() {
        assert_eq!(capped_count(6, None), 6);
        assert_eq!(capped_count(6, Some(1)), 1);
        assert_eq!(capped_count(2, Some(5)), 2);
        assert_eq!(capped_count(0, Some(1)), 0);
    }

    #[test]
    fn parse_seed_accepts_decimal_and_hex_prefixes() {
        assert_eq!(parse_seed("42"), 42);
        assert_eq!(parse_seed("0x51a7ed01"), 0x51a7_ed01);
        assert_eq!(parse_seed("0X51A7ED01"), 0x51a7_ed01);
    }

    #[test]
    fn explicit_seed_reproduces_every_branch_without_skipping() {
        let mut master_calls = 0usize;
        let targeted = history_seeds_for(1, Some(99), Some(1), || {
            master_calls += 1;
            0
        });
        let untargeted = history_seeds_for(39, Some(99), Some(1), || {
            master_calls += 1;
            0
        });
        assert_eq!(targeted, vec![99]);
        assert_eq!(untargeted, vec![99]);
        assert_eq!(
            master_calls, 0,
            "explicit RIZZDB_SEED must never draw random master seeds"
        );

        let random = history_seeds_for(5, None, Some(2), || 7);
        assert_eq!(random, fixed_seeds(2, 7));
    }

    #[test]
    fn fixed_and_random_seeds_skip_fixed_on_explicit_seed() {
        let mut master_calls = 0usize;
        let explicit = fixed_and_random_seeds_for([10, 20, 30], 8, Some(99), Some(1), || {
            master_calls += 1;
            0
        });
        assert_eq!(explicit, vec![99]);
        assert_eq!(master_calls, 0);

        let combined = fixed_and_random_seeds_for([10, 20], 4, None, Some(2), || 7);
        let mut expected = vec![10, 20];
        expected.extend(fixed_seeds(2, 7));
        assert_eq!(combined, expected);
    }
}
