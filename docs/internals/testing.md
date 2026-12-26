# Testing & Verification Guide

Database bugs—silent data loss after crashes, compaction corruption, isolation anomalies,
storage/index divergence, and wire mismatches—require deterministic simulation and independent
oracles alongside ordinary unit tests.

## 1. Core Principles

1. **Deterministic seams first:** Subsystem and recovery tests run over in-memory `SimVfs` +
   `SimClock` with `RIZZDB_SEED=<seed>` so torn writes, crash-at-every-op, and I/O faults run in
   milliseconds and reproduce from one printed seed.
2. **Independent oracles:** Cross-check against a sequential reference model (`tests/model`),
   across storage layouts (`reference` / `lsm` / `column`), across query equivalences (SQLancer
   TLP/NoREC/DQE), and against live PostgreSQL 19 and real ORMs.
3. **Two-speed CI:** Fast push CI (`ci.yml`) runs in `dev` (`debug = 0`) with bounded seeds and
   5 s `nextest` timeouts. Heavy sweeps, sanitizers, real-FS crashes, fuzzing, and full PG/ORM
   matrices run in `nightly.yml` and weekly workflows.
4. **Strict feature isolation:** Fault hooks, type/value agreement checks, and storage overrides
   (`RIZZDB_STORAGE`, `RIZZDB_LSM_TINY`) stay behind `testing` / `verify` Cargo features so
   production and benchmark binaries never compile test hooks.

## 2. Verification Layers

| Layer | Suites & Locations | What It Proves |
| --- | --- | --- |
| **1. Fast Push Gate** | Unit tests (`src/`), grouped `tests/fast/` & `tests/suite/`, SLT (`rizzdb-query/tests/slt/`), `roaring_calibration`, `tls_calibration`, `alloc_telemetry`, `shuttle_` (`rizzdb-txn`) & `--cfg loom` type-check, `xtask check-disallowed`, `xtask health --check`, `records.py check`, `compat-smoke.py` | Codec/type/planner invariants, fast `SimVfs` recovery, `pgwire` & server lifecycles, SQL edge cases, Roaring/TLS/server `CountingAlloc` calibration, lint/doc/dependency/structural ratchets, live PG 19 + SQLAlchemy/psycopg smoke. |
| **2. Oracles & Differentials** | `tests/diff/`, `sql_oracle_harness/`, `spill_oracle_harness/`, `ltm-oracle` (larger-than-memory spill), `rizzdb-bench::drift_oracle` (`N`-vs-`4N` `CountingAlloc` coverage across every `DataType`), stateful shrinking & metamorphic suites, type-agreement oracle, resource-cap oracle (`rizzdb-bench/tests/resource/`), `release-checked` `lsm-tiny` & `storage-column` | Row/column/index/model equivalence, spill & LTM equivalence + zero leaked `MemoryManager` reservations, bounded `CountingAlloc` memory drift, strict type/wire agreement, bounded RAM/time under generated hostile SQL. |
| **3. Simulation, Concurrency & Faults** | Whole-engine simulator (`rizzdb-experiment sim`, 1M ops nightly / 10M weekly), `loom` (`--cfg loom` across `core`/`log`/`store`/`txn`/`lsm`/`index`), `shuttle` + `SimExecutor` (`--cfg shuttle`), `hostile_env`, `verify_scrub`, ASan/LSan/TSan/Miri, `CountingAlloc` & `stats_alloc` memory-bound binaries, `real-fs-crash.py` (1,000 `SIGKILL` + LazyFS cycles) | Zero lost committed writes, crash-consistency across kill/power-loss/bit-rot, race/deadlock/memory-safety freedom, bounded RSS. |
| **4. Decoders & Fuzzing** | `fuzz/` (`cargo-fuzz` targets + committed corpus), `fuzz-smoke.py` nightly, sharded `fuzz-weekly.yml` | Panic- and OOM-free decoding across SQL, `pgwire`, `core` parsers, WAL, manifest, `.run`, `.seg`, `.blb`, and spill formats. |
| **5. Real-World PG & Cross-OS** | `verify-pg-compat.py` (`pg_regress` suite, SQLancer, SQLsmith, Hermitage/Elle, `pg_isolation` specs), `verify-blackbox.py`, `test-pg-drivers.py`, `verify-orm-compat.py` (SQLAlchemy, Drizzle, `sqlx`, `psql`, `psycopg`), `macos-smoke.yml` | End-to-end PostgreSQL 19 client/ORM parity, black-box fault handling (`EMFILE`, `ENOSPC`, corruption), and macOS/BSD POSIX parity. |

## 3. Everyday Commands

```bash
# Fast iteration on one crate (set RUSTFLAGS below to reuse check-closeout.py's mold cache)
cargo nextest run -p rizzdb-txn --profile ci
cargo clippy -p rizzdb-txn --all-targets
cargo xtask check-disallowed                         # source, ref, dependency, and user-doc lints
cargo xtask count-lines                              # production/support/test line counts
cargo xtask health                                   # structural subsystem telemetry

# Local pre-push gate (1:1 parity with push ci.yml)
scripts/setup-devbox.py --check || scripts/setup-devbox.py --with-cache  # PG 19 + Python clients + CI-warmed Cargo cache (`scripts/devbox-cache.py restore` for cache only)
scripts/check-closeout.py --pre-push && git push origin HEAD:main        # split cold builds with --build-only / --no-build

# Deeper local verification
scripts/check-closeout.py --pre-nightly              # slow tier + column fast + lsm-tiny smoke + drift_oracle + alloc_telemetry (release-checked)
scripts/check-closeout.py --differentials            # release [profile.differentials] oracles
scripts/check-closeout.py                            # full local matrix (loom, shuttle, doctests)
scripts/check-scripts.py                             # required when scripts/ changes
gh workflow run nightly.yml                          # hosted full Linux verification matrix
```

Other targeted suites:
- Frontend (`web/`): `(cd web && npm run check)`
- Full ORM / PG / black-box / fuzz / crash checks: `scripts/verify-orm-compat.py --server-bin target/debug/rizzdb-server --require-all`, `scripts/verify-pg-compat.py`, `scripts/verify-blackbox.py --server-bin target/debug/rizzdb-server`, `scripts/fuzz-smoke.py`, `scripts/real-fs-crash.py`.
- Performance A/B (same host): `scripts/bench-smoke.py` (release A/B on `oltp-embedded`, `fts-probe`, `eshop-analytics`, `items`).
- Replay an oracle across commits: `scripts/oracle-at.py resource <fix>^ <fix> --seeds 2`.

## 4. Reproducing Failures

```bash
# Exact randomized seed (overrides RIZZDB_SEED_CAP)
RIZZDB_SEED=<seed> cargo nextest run <test_name>

# Storage mode / aggressive flushing / release-checked
RIZZDB_STORAGE=column RIZZDB_LSM_TINY=1 cargo nextest run --cargo-profile release-checked <test_name>

# Memory drift / CountingAlloc calibration
cargo nextest run -p rizzdb-bench --test drift_oracle --cargo-profile release-checked
cargo nextest run -p rizzdb-server --test alloc_telemetry --profile ci

# Loom / Shuttle concurrency models
RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p <crate> --release --lib loom_<test>
RIZZDB_SEED=<seed> RUSTFLAGS="--cfg shuttle" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib <test>
```

Set `CARGO_PROFILE_DEV_DEBUG=line-tables-only` (or `2`) when attaching a debugger (`[profile.dev]`
defaults to `debug = 0` for fast incremental builds).

## 5. Checklist When Adding Tests

1. **Pick the cheapest tier with real signal:** deterministic unit / `tests/fast/` / `tests/suite/`
   stay under 1 s (`[profile.ci]` kills at 5 s); multi-storage sweeps go in `tests/diff/`;
   exhaustive crash/stress loops go in `tests/slow/`.
2. **Use existing grouped binaries** (`tests/{fast,suite,diff,slow}/main.rs`) to avoid extra link
   overhead; keep standalone top-level `tests/*.rs` binaries only for `#[global_allocator]` memory
   bounds. Prefer `tests/fast/` over `src/` for black-box tests.
3. **Use `SimVfs`, `SimClock`, and `rizzdb_seed`** (`for_each_seed`, `history_seeds`,
   `proptest_config`) instead of real disks or sleeps; never assert on wall-clock sleeps (poll an
   observable condition under a generous deadline).
4. **Use `shuttle` for engine concurrency** and `loom` (with `rizzdb_log::testing::LoomVfs`, never
   `SimVfs`) for small lock-free/atomic state machines.
5. **Keep `scripts/tests/` fast and in-process** (call `module.main(argv)` with mocks).
6. **Avoid hardcoded IDs or data-only cache totals:** capture the returned `IndexId` and remember
   that run metadata shares `BlockCache`.
