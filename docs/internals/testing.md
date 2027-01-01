# Testing & Verification Guide

Database bugs—silent data loss after crashes, compaction corruption, isolation anomalies,
storage/index divergence, and wire mismatches—require deterministic simulation and independent
oracles alongside ordinary unit tests.

## 1. Core Principles

1. **Deterministic seams first:** Subsystem and recovery tests run over in-memory `SimVfs` +
   `SimClock` with `RIZZDB_SEED=<seed>` so torn writes, crash-at-every-op, and I/O faults run in
   milliseconds and reproduce from one printed seed.
2. **Independent oracles:** Cross-check against a sequential reference model ([`tests/model`](../../tests/model)),
   across storage layouts (`reference` / `lsm` / `column`), across query equivalences (SQLancer
   NoREC/TLP/DQE), and against live PostgreSQL 19 and real ORMs.
3. **Tiered CI:** Fast push CI ([`ci.yml`](../../.github/workflows/ci.yml)) runs in `dev` (`debug = 0`) with bounded seeds and
   `5 s` timeouts; heavy sweeps, sanitizers, real-FS crashes, fuzzing, and full PG/ORM matrices
   run daily/weekly.
4. **Strict feature isolation:** Fault hooks and storage overrides (`RIZZDB_STORAGE`,
   `RIZZDB_LSM_TINY`) stay behind `testing` / `verify` features so production binaries never
   compile test hooks.

## 2. Testing Tiers & CI Cadence

| Tier | Where & When | Profile & Bounds | Scope |
| --- | --- | --- | --- |
| **Local fast** | `cargo nextest run -p <crate> --profile ci` | `dev`, `5 s` timeout | Unit tests (`src/`), `crates/<crate>/tests/fast/`, `crates/<crate>/tests/suite/`, `clippy`, `xtask`. |
| **Push gate** | Every push ([`ci.yml`](../../.github/workflows/ci.yml), [`scripts.yml`](../../.github/workflows/scripts.yml); local: `check-closeout.py --pre-push`) | `dev`, `PROPTEST_CASES=32`, `RIZZDB_SEED_CAP=1`, `5 s` timeout (`> 1 s` solo warning) | `fmt`, `clippy`, `xtask check-disallowed`, `xtask health --check`, `cargo doc`, fast/suite/SLT, calibration & `alloc_telemetry`, `slab_cache_bench`, `oom_drift_oracle`, fast `drift_oracle` smoke, `shuttle_`, `--cfg loom` & `--cfg kani` compile checks ([`check-kani.py`](../../scripts/check-kani.py)), live PG 19 + ORM smoke ([`compat-smoke.py`](../../scripts/compat-smoke.py)). |
| **Pre-nightly & diffs** | Local (`--pre-nightly`, `--differentials`) & daily [`nightly.yml`](../../.github/workflows/nightly.yml) | `release-checked` & `[profile.differentials]`, uncapped seeds | `crates/<crate>/tests/slow/`, `crates/<crate>/tests/diff/`, `RIZZDB_STORAGE=column`, `RIZZDB_LSM_TINY=1`, `drift_oracle`, `oom_drift_oracle`, `resource-cap` hostile SQL oracle. |
| **Daily deep** | Scheduled daily ([`nightly.yml`](../../.github/workflows/nightly.yml)) | `release` / `release-checked`, uncapped seeds | Full matrix, `loom_`, `shuttle_`, `cargo-kani` CBMC proofs, `ltm-oracle`, [`fuzz-smoke.py`](../../scripts/fuzz-smoke.py), 1M-op `sim`, [`real-fs-crash.py`](../../scripts/real-fs-crash.py) (`SIGKILL` + `LazyFS`), `ASan`/`LSan`, `TSan`, `Miri`, full PG 19 ([`verify-pg-compat.py`](../../scripts/verify-pg-compat.py)), [`verify-blackbox.py`](../../scripts/verify-blackbox.py), drivers & ORMs. |
| **Weekly & on-demand** | Weekly ([`sim-weekly.yml`](../../.github/workflows/sim-weekly.yml), [`fuzz-weekly.yml`](../../.github/workflows/fuzz-weekly.yml), [`macos-smoke.yml`](../../.github/workflows/macos-smoke.yml)); manual ([`test-strength-weekly.yml`](../../.github/workflows/test-strength-weekly.yml)) | Rotating non-overlapping seed windows | `>= 10M`-op `sim` + 300-run `crash-campaign`, sharded deep `cargo-fuzz`, macOS/BSD POSIX smoke; on-demand `llvm-cov --branch` & `cargo-mutants`. |

## 3. Tools & Oracles Explained

### Durability, Simulation & Crash Recovery
- **`SimVfs` & `SimClock` (`rizzdb-log`):** In-memory VFS and deterministic clock injecting torn
  writes, dropped unsynced writes, `ENOSPC`, `EIO`, `IoBatch` short-read/cancel/retry faults, and
  crash-at-every-operation faults.
- **Whole-engine `sim` & `crash-campaign` (`rizzdb-experiment`, [`scripts/crash-campaign.py`](../../scripts/crash-campaign.py)):**
  Drives randomized multi-client DDL/DML, checkpoints, compactions, and crashes against the
  in-memory reference model ([`tests/model`](../../tests/model)) to prove zero lost committed writes (`1M` ops daily,
  `10M` ops + 300-run multi-storage crash campaign weekly).
- **[`real-fs-crash.py`](../../scripts/real-fs-crash.py) (`SIGKILL` + `LazyFS`):** Complements `SimVfs` on real Linux syscalls:
  sends `SIGKILL` to `rizzdb-server` over **LazyFS** (a FUSE filesystem that drops un-`fsync`ed
  page-cache writes on crash) to catch missing `fsync`/dir-sync bugs.
- **`verify_scrub` & `hostile_env`:** Exercises online/offline `VERIFY` under bit-rot, truncated
  files, `EMFILE`, and `ENOSPC` so corruption is caught without misclassifying transient I/O errors.

### Concurrency, Formal Verification & Memory Safety
- **`Loom` (`--cfg loom`):** Exhaustive atomic memory-ordering model checker for small lock-free
  state machines (`MemoryManager`, locks, commit flags; uses `LoomVfs`, never `SimVfs`).
- **`Shuttle` + `SimExecutor` (`--cfg shuttle`):** Randomized PCT scheduler scaling to full
  multi-threaded `EngineInner` transactions over `SimVfs` to catch races, livelocks, and deadlocks.
- **`cargo-kani` (`#[cfg(kani)]`, CBMC):** Bit-precise bounded model checking directly over
  production kernels — binary/wire/SCRAM/DER decoders, `Value` & key-codec order invariants,
  tracked memory & slab-arbitrator accounting, column bit-packing & safe-Rust LZ4, FTS WAND/BM25
  bounds, window/join/GUC state machines, and manifest format gates ([ADR-0118](../adr/0118-offline-cargo-kani-formal-verification-scope-and.md), [ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md),
  [ADR-0122](../adr/0122-sizeclassslabcache-and-unified-blockcache.md)).
- **`ASan` / `LSan` / `TSan` & `Miri`:** Nightly sanitizers for bounds/leak/race detection, plus
  `Miri` abstract-machine UB/aliasing checks over low-level allocator code ([`memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs)).

### SQL & Transaction Correctness
- **Multi-storage & reference differentials ([`tests/model`](../../tests/model), `RIZZDB_STORAGE=column`,
  `RIZZDB_LSM_TINY=1`):** Compares `Row`, `Column`, and `ScanOnly` against the reference model;
  `RIZZDB_LSM_TINY=1` forces tiny runs so flush/compaction bugs trigger on small inputs.
- **`SLT` ([`rizzdb-query/tests/slt/`](../../crates/rizzdb-query/tests/slt/)) & `pg_regress` ([`verify-pg-compat.py`](../../scripts/verify-pg-compat.py)):** Curated SQL and
  PostgreSQL 19 conformance suites (types, casts, NULL/3VL, joins, aggregates, windows, CTEs, DDL).
  Intentional wire/cell diffs are catalogued in [`tests/pg_regress/rulings.toml`](../../tests/pg_regress/rulings.toml) (machine-audited for
  zero stale rules and refusing to mask `XX*` internal errors), `-- @tie-keys` normalizes
  tie-group ordering for `DISTINCT ON`, `ORDER BY ... LIMIT`, and `FETCH FIRST ... WITH TIES`, and
  `-- @expect-error` marks intentional error tests (unannotated dual-error DDL emits a warning).
- **`sql_oracle_harness` ([`tests/diff/sql_oracle.rs`](../../crates/rizzdb-query/tests/diff/sql_oracle.rs)):** Seed-driven differential sweeps across
  storage layouts, checkpoints, `ALTER TABLE`, indexes, compaction, and adversarial SQL.
- **SQLancer & 4-way SQLsmith ([`scripts/sqlancer_oracles.py`](../../scripts/sqlancer_oracles.py)):** Generative oracles against live PG 19 —
  *NoREC* (optimized vs. full-scan rewrite), *TLP* (`p` / `NOT p` / `IS NULL` partition union),
  *DQE* (`SELECT`/`UPDATE`/`DELETE` predicate parity), and *4-way compositional SQLsmith* across all
  PG types, DML, and `SAVEPOINT` comparing (1) optimized indexed plans, (2) unoptimized/no-index
  plans, (3) tight-memory forced spill, and (4) live PG 19 over `pgwire`.
- **Hermitage / Elle & `pg_isolation`:** Verifies MVCC Snapshot Isolation anomalies and concurrent
  DDL/DML schedules against PostgreSQL semantics.
- **Drivers & ORMs ([`test-pg-drivers.py`](../../scripts/test-pg-drivers.py), [`verify-orm-compat.py`](../../scripts/verify-orm-compat.py), [`verify-blackbox.py`](../../scripts/verify-blackbox.py)):** End-to-end
  `pgwire`, SCRAM-SHA-256, TLS, `COPY`, and real clients (`psql`, `psycopg`, `sqlx`, SQLAlchemy,
  Alembic, Go `pgx/v5`, Drizzle), including the frozen held-out compatibility corpus
  ([`tests/held_out/alembic`](../../tests/held_out/alembic) and [`tests/held_out/pgx`](../../tests/held_out/pgx) and [`tests/pg_regress/held_out_saas_analytics.sql`](../../tests/pg_regress/held_out_saas_analytics.sql)) and black-box
  fault handling.

### Memory, Spill, Failpoints & Resource Bounds
- **`CountingAlloc`, `MemoryDriftTracker` & `QueryAllocScope` (`rizzdb-core`):** Exact live/peak
  heap accounting with deterministic one-shot hard caps (`set_cap`), fail-at-*k*-th-alloc
  (`set_fail_after`), lock-free `allocated - reserved` drift watermarks (`MemoryDriftTracker`), and
  per-query telemetry (`alloc_telemetry`).
- **Drift, OOM & calibration oracles (`drift_oracle`, `oom_drift_oracle`, `slab_cache_bench`,
  `roaring_calibration`, `tls_calibration`):** `drift_oracle` verifies `O(N)` scaling (`N` vs. `4N`,
  `delta_tracked >= 0.75 * delta_actual`, zero post-drop leaks) across data types, SQL operators,
  maintenance, and wire paths under `CountingAlloc`; `oom_drift_oracle` exercises fail-at-*k* OS OOM,
  `RetryAfterReclaiming`, Row + Column spill/DML, and TCP `pgwire` SQLSTATE `53200` + `/metrics`
  untracked-byte bounds; `slab_cache_bench` verifies slab cache churn, pin stress, and `IoBatch`
  throughput; calibration suites bound wrapped third-party crates (`roaring`, `rustls`).
- **`OnIndex(k)` OOM & Cancel failpoints (`on_index_failpoints`, `on_index_pgwire`):** Deterministic
  step-by-step countdown failpoints on `MemoryManager` reservations and cancel checks across
  `k = 1..N` verifying zero panics, zero leaked reservations, bounded cancel latency, and strict
  `VERIFY` error classification.
- **Type & value agreement oracle (`rizzdb_core::result::check_type_agreement`, `type-oracle`):**
  Under `rizzdb-query`'s `testing` feature (enabled in all unit, SLT, differential, and fuzz test
  builds; compiled out of production), every row-returning SQL entry point describes the statement
  on the same snapshot, verifies result column names/types and `DataType::admits` per non-NULL
  value (`Column::push` also asserts `admits` under `type-oracle`), and cross-checks `rizzdb_sql::bind`
  with `check_final_types` using typed `TypeAgreementError`/`AgreementError` diagnostics.
- **`spill_oracle_harness`, `ltm-oracle` & `resource-cap` ([`crates/rizzdb-bench/tests/resource/`](../../crates/rizzdb-bench/tests/resource/)):**
  Verify spilled execution matches in-memory results with zero leaked reservations (including
  larger-than-memory datasets in `ltm-oracle`). The `resource` oracle installs `CountingAlloc` as
  the global allocator against a seeded fixture (8 MiB query pool, 1 s timeout, 16 MiB engine
  budget, 2 MiB thread stack, 48 MiB hard allocator cap = 6× pool) and runs pinned reproducers
  plus 400 generated wide-row/deep-expression/nested-derived-table cases per seed across 4 seeds
  (row + column) in crash-isolated child processes; any crash, cap overrun, or > 2 s post-timeout
  stall fails with a one-line `RIZZDB_SEED=... RIZZDB_RESOURCE_CASE=...` reproducer
  (`RIZZDB_RESOURCE_UNCAPPED` / `RIZZDB_RESOURCE_SQL` support ad-hoc profiling).

### Fuzzing, Static Guardrails & Test Strength
- **`cargo-fuzz` ([`fuzz/`](../../fuzz/), [`fuzz-smoke.py`](../../scripts/fuzz-smoke.py), [`fuzz-weekly.yml`](../../.github/workflows/fuzz-weekly.yml)):** Coverage-guided libFuzzer
  targets with committed corpora across SQL, `pgwire`, `core` parsers, WAL, manifest, `.run`,
  `.seg`, `.blb`, and spill formats, paired with an automated `llvm-cov` coverage gate
  (`fuzz-smoke.py --check-coverage`) verifying corpora penetrate past header/CRC gates into payload
  decoding.
- **Static guardrails (`cargo xtask check-disallowed`, `cargo xtask health --check`):** AST/token
  push gates enforcing `unsafe` confinement, deterministic seams, [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md) memory rules, crate
  dependency direction, and structural health ratchets.
- **On-demand test strength ([`test-strength-weekly.yml`](../../.github/workflows/test-strength-weekly.yml)):** Manual `workflow_dispatch` workflow
  for branch coverage (`llvm-cov --branch`) and mutation testing (`cargo-mutants`).

## 4. Everyday Commands & Reproduction

```bash
# Fast iteration on one crate
cargo nextest run -p rizzdb-txn --profile ci
cargo clippy -p rizzdb-txn --all-targets
cargo xtask check-disallowed && cargo xtask health --check

# Local verification gate (1:1 with ci.yml; `--changed [--since REF]` scopes to affected crates/smokes; split cold builds with --build-only / --no-build)
scripts/check-closeout.py --pre-push --changed
scripts/check-closeout.py --pre-push

# Deeper local verification
scripts/check-closeout.py --pre-nightly       # slow + column fast + lsm-tiny + drift_oracle + alloc_telemetry
scripts/check-closeout.py --differentials     # release [profile.differentials] oracles
scripts/check-closeout.py                     # full local matrix (loom, shuttle, doctests)
scripts/check-scripts.py                      # required when scripts/ changes

# Offline CBMC formal verification (install once: `cargo install --locked kani-verifier --version 0.69.0 && cargo kani setup`)
scripts/check-kani.py --timeout 300             # all Kani crates with process-group cleanup
scripts/check-kani.py --crates rizzdb-core,rizzdb-lsm,rizzdb-server

# Reproducing failures (exact seed, storage/flush mode, memory, concurrency)
RIZZDB_SEED=<seed> cargo nextest run <test_name>
RIZZDB_STORAGE=column RIZZDB_LSM_TINY=1 cargo nextest run --cargo-profile release-checked <test_name>
cargo nextest run -p rizzdb-bench --test drift_oracle --cargo-profile release-checked
RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p <crate> --release --lib loom_<test>
RIZZDB_SEED=<seed> RUSTFLAGS="--cfg shuttle" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib <test>
```

Set `CARGO_PROFILE_DEV_DEBUG=line-tables-only` (or `2`) when attaching a debugger (`[profile.dev]`
defaults to `debug = 0`). Targeted scripts: `(cd demo/web && npm run check)`, [`scripts/verify-pg-compat.py`](../../scripts/verify-pg-compat.py),
[`scripts/verify-orm-compat.py`](../../scripts/verify-orm-compat.py), [`scripts/verify-blackbox.py`](../../scripts/verify-blackbox.py), [`scripts/fuzz-smoke.py`](../../scripts/fuzz-smoke.py),
[`scripts/real-fs-crash.py`](../../scripts/real-fs-crash.py), [`scripts/bench-smoke.py`](../../scripts/bench-smoke.py), [`scripts/oracle-at.py`](../../scripts/oracle-at.py).

## 5. Checklist When Adding Tests

1. **Pick the cheapest tier with real signal:** unit / `crates/<crate>/tests/fast/` / `crates/<crate>/tests/suite/` under `1 s`
   (`5 s` CI kill); multi-storage sweeps in `crates/<crate>/tests/diff/`; heavy crash/stress loops in `crates/<crate>/tests/slow/`.
2. **Use grouped binaries** (`crates/<crate>/tests/<tier>/main.rs`) to avoid link overhead; reserve
   standalone `tests/*.rs` binaries for `#[global_allocator]` bounds. Prefer `crates/<crate>/tests/fast/` over
   `src/` for black-box tests.
3. **Use `SimVfs`, `SimClock`, and `rizzdb_seed`** (`for_each_seed`, `history_seeds`,
   `proptest_config`) — never wall-clock sleeps.
4. **Use `shuttle` for engine concurrency** and `loom` (with `LoomVfs`, never `SimVfs`) for small
   lock-free state machines.
5. **Keep [`scripts/tests/`](../../scripts/tests/) fast and in-process** (call `module.main(argv)` with mocks).
6. **Keep push-CI and `--pre-nightly` `nextest` steps unified under `--workspace`:** filter with
   `-E 'package(...) & ...'` instead of `-p <crate>` (which drops `rizzdb-server`'s `rustix`
   features and forces Cargo to recompile workspace crates), and keep any new no-dev binary inside
   the single `build runtime bins` step (enforced by [`scripts/tests/check_closeout_test.py`](../../scripts/tests/check_closeout_test.py)).
