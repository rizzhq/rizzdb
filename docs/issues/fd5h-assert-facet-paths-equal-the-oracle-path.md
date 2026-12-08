---
id: ISS-fd5h
title: "Assert facet_paths_equal_the_oracle path coverage on fixed seeds to eliminate CI flake"
status: done
priority: P2
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-fd5h — Assert facet_paths_equal_the_oracle path coverage on fixed seeds to eliminate CI flake

## Goal

In CI run 48043869267 (job 147399856259), `rizzdb-query::facet_paths facet_paths_equal_the_oracle::lsm` failed at `crates/rizzdb-query/tests/facet_paths.rs:441` with `Lsm seed 12612751031677238408: automatic paths {"Bitmap": 81, "Fetch": 3, "Scan": 96}` (reproducible on both `Lsm` and `Reference` with `RIZZDB_SEED=12612751031677238408`). All 180 oracle and forced-path correctness checks pass for that seed; only the per-seed statistical coverage assertion (`paths["Fetch"] >= 5`) fails because the row-primary cost model's ~24 % `Fetch` crossover (ISS-0103) makes `Fetch` sparse enough on 5-value tables that some random seeds draw fewer than 5 `Fetch` answers out of 180 checks.

Assert automatic path coverage over a deterministic `fixed_seeds` set (matching `facet_bands.rs` and ADR-0011), while continuing to verify random seeds and the failing seed `12612751031677238408` against the oracle without per-seed path count assertions.

## Outcome

- Updated `facet_paths_equal_the_oracle` in `crates/rizzdb-query/tests/facet_paths.rs` to assert automatic path counts (`Bitmap`, `Fetch`, `Scan` >= 5 on `Reference`/`Lsm`; `Bitmap`, `Scan` >= 5 on `Column`) only over `rizzdb_model::seed::fixed_seeds(3, FACET_PATH_COVERAGE_MASTER)` (`0x24f0`), while still running 2 fresh `history_seeds` plus the regression seed `FEW_FETCH_PATHS_SEED` (`12_612_751_031_677_238_408`) against the oracle and forced-path checks on every run (and supporting single-seed `RIZZDB_SEED` reproduction).
- Verified locally (local checks only; hosted CI runs on push):
  - `cargo nextest run -p rizzdb-query --test facet_paths` (14/14 passed), plus `RIZZDB_SEED=12612751031677238408`, `RIZZDB_LSM_TINY=1`, `RIZZDB_STORAGE=column`, and `--stress-count 10` on `facet_paths_equal_the_oracle` (10/10 passed).
  - `cargo fmt --all --check`, `cargo xtask check-disallowed`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, and `cargo nextest run --workspace --profile ci` (1527/1527 passed).
