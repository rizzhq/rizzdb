# Testing & Verification Guide

## At a Glance

Database bugs — silent data loss after crashes, compaction corruption, isolation anomalies, storage/index divergence, and wire mismatches — rarely surface in ordinary unit tests. RizzDB layers **static compile-time gates**, **deterministic in-memory simulation (`SimVfs`/`SimClock`)**, **independent differential oracles** (reference model, storage layouts, SQLancer, live PostgreSQL 19), **memory/OOM drift oracles**, **concurrency model checkers (`loom`/`shuttle`)**, and **CBMC formal proofs (`cargo-kani`)** into a tiered CI pyramid.

```mermaid
flowchart TB
    t1["Push Gate (~minutes, dev profile)\nfmt · clippy · xtask lints · fast/suite/SLT · shuttle_ · loom/kani compile · PG 19 & ORM smoke"]
    t2["Pre-Nightly & Differentials (release-checked)\nslow · diff · column & lsm-tiny · drift_oracle · oom_drift_oracle · resource-cap"]
    t3["Daily Deep (nightly.yml + macos-smoke.yml)\n1M-op sim · LazyFS SIGKILL · cargo-kani CBMC · loom_ · ASan/TSan/Miri · fuzz-smoke · full PG 19 & ORMs · macOS smoke"]
    t4["Weekly & On-Demand\n>=10M-op sim + 300-run crash-campaign · deep sharded cargo-fuzz · llvm-cov / cargo-mutants"]
    t1 --> t2 --> t3 --> t4
```

### Core Principles

1. **Deterministic seams first:** Subsystem and recovery tests run over in-memory `SimVfs` + `SimClock` with `RIZZDB_SEED=<seed>` so torn writes, crash-at-every-op, and I/O faults run in milliseconds and reproduce from one printed seed.
2. **Independent oracles:** Cross-check against a sequential reference model ([`tests/model`](../../tests/model)), across storage layouts (`reference` / `lsm` / `column`), across SQL equivalences (SQLancer NoREC/TLP/DQE), and against live PostgreSQL 19 and real ORMs.
3. **Tiered CI:** Push CI ([`ci.yml`](../../.github/workflows/ci.yml)) runs in `dev` (`debug = 0`) with bounded seeds and `5 s` timeouts; heavy sweeps, sanitizers, real-FS crashes, fuzzing, and full PG/ORM matrices run daily/weekly.
4. **Strict feature isolation:** Fault hooks and storage overrides (`RIZZDB_STORAGE`, `RIZZDB_LSM_TINY`) stay behind `testing` / `verify` features so production binaries never compile test hooks.

---

## 1. Testing Tiers & CI Cadence

| Tier | Where & When | Profile & Bounds | Scope |
| --- | --- | --- | --- |
| **Local fast** | `cargo nextest run -p <crate> --profile ci` | `dev`, `5 s` timeout | Unit tests (`src/`), `crates/<crate>/tests/fast/`, `crates/<crate>/tests/suite/`, `clippy`, `xtask` |
| **Push gate** | Every push ([`ci.yml`](../../.github/workflows/ci.yml), [`scripts.yml`](../../.github/workflows/scripts.yml); local: `check-closeout.py --pre-push`) | `dev`, `PROPTEST_CASES=32`, `RIZZDB_SEED_CAP=1`, `5 s` timeout (`> 1 s` solo warning) | `fmt`, `clippy`, `xtask check-disallowed`, `xtask health --check`, `cargo doc`, fast/suite/SLT, calibration & `alloc_telemetry`, `slab_cache_bench`, `oom_drift_oracle`, fast `drift_oracle` smoke, `shuttle_`, `--cfg loom` & `--cfg kani` compile checks ([`check-kani.py`](../../scripts/check-kani.py)), live PG 19 + ORM smoke ([`compat-smoke.py`](../../scripts/compat-smoke.py)) |
| **Pre-nightly & diffs** | Local (`--pre-nightly`, `--differentials`) & daily [`nightly.yml`](../../.github/workflows/nightly.yml) | `release-checked` & `[profile.differentials]`, uncapped seeds | `crates/<crate>/tests/slow/`, `crates/<crate>/tests/diff/`, `RIZZDB_STORAGE=column`, `RIZZDB_LSM_TINY=1`, `drift_oracle`, `oom_drift_oracle`, `resource-cap` hostile SQL oracle |
| **Daily deep** | Scheduled daily ([`nightly.yml`](../../.github/workflows/nightly.yml), [`macos-smoke.yml`](../../.github/workflows/macos-smoke.yml)) | `release` / `release-checked`, uncapped seeds | Full matrix, `loom_`, `shuttle_`, `cargo-kani` CBMC proofs, `ltm-oracle`, [`fuzz-smoke.py`](../../scripts/fuzz-smoke.py), 1M-op `sim`, [`real-fs-crash.py`](../../scripts/real-fs-crash.py) (`SIGKILL` + `LazyFS`), `ASan`/`LSan`, `TSan`, `Miri`, full PG 19 ([`verify-pg-compat.py`](../../scripts/verify-pg-compat.py)), [`verify-blackbox.py`](../../scripts/verify-blackbox.py), drivers & ORMs, macOS/BSD POSIX smoke |
| **Weekly & on-demand** | Weekly ([`sim-weekly.yml`](../../.github/workflows/sim-weekly.yml), [`fuzz-weekly.yml`](../../.github/workflows/fuzz-weekly.yml)); manual ([`test-strength-weekly.yml`](../../.github/workflows/test-strength-weekly.yml)) | Rotating non-overlapping seed windows | `>= 10M`-op `sim` + 300-run `crash-campaign`, sharded deep `cargo-fuzz`; on-demand `llvm-cov --branch` & `cargo-mutants` |

---

## 2. Tools & Oracles Explained

### Durability, Concurrency & Formal Verification

| Tool / Suite | What It Catches | How It Works |
| --- | --- | --- |
| **`SimVfs` & `SimClock`** (`rizzdb-log`) | Torn writes, dropped unsynced writes, `ENOSPC`/`EIO`, `IoBatch` faults | Deterministic in-memory VFS + clock with crash-at-every-operation injection |
| **Whole-engine `sim` & `crash-campaign`** (`rizzdb-experiment`, [`crash-campaign.py`](../../scripts/crash-campaign.py)) | Lost committed writes, recovery/compaction bugs | Multi-client randomized DDL/DML + checkpoints + crashes checked against [`tests/model`](../../tests/model) (`1M` daily, `10M` + 300-run campaign weekly) |
| **[`real-fs-crash.py`](../../scripts/real-fs-crash.py)** (`SIGKILL` + `LazyFS`) | Missing `fsync` / `sync_dir` on real Linux syscalls | Kills `rizzdb-server` over LazyFS (FUSE dropping un-`fsync`ed page cache) |
| **`verify_scrub` & `hostile_env`** | Bit-rot masking, misclassified transient I/O errors | Exercises online/offline `VERIFY` under bit-rot, truncation, `EMFILE`, `ENOSPC` |
| **`Loom` (`--cfg loom`)** | Atomic memory-ordering bugs in small lock-free machines | Exhaustive interleaving over `LoomVfs` (never `SimVfs`) for `MemoryManager`, locks, commit flags |
| **`Shuttle` + `SimExecutor` (`--cfg shuttle`)** | Races, livelocks, deadlocks across full `EngineInner` | Randomized PCT scheduler over multi-threaded `SimVfs` transactions |
| **`cargo-kani` (`#[cfg(kani)]`)** | Decoder panics, overflow, accounting & ordering violations | Bit-precise CBMC proofs directly over production kernels ([ADR-0118](../adr/0118-offline-cargo-kani-formal-verification-scope-and.md), [ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md), [ADR-0122](../adr/0122-sizeclassslabcache-and-unified-blockcache.md)) |
| **`ASan` / `LSan` / `TSan` & `Miri`** | Memory leaks, data races, UB/aliasing in [`memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs) | Nightly sanitizer and Miri runs |

### SQL, Transaction & Driver Compatibility Oracles

| Tool / Suite | Scope |
| --- | --- |
| **Multi-storage differentials** ([`tests/model`](../../tests/model), `RIZZDB_STORAGE=column`, `RIZZDB_LSM_TINY=1`) | Compares `Row`, `Column`, and `ScanOnly` against the reference model; `RIZZDB_LSM_TINY=1` forces tiny runs so flush/compaction bugs surface on small inputs |
| **`SLT` & `pg_regress`** ([`slt/`](../../crates/rizzdb-query/tests/slt/), [`verify-pg-compat.py`](../../scripts/verify-pg-compat.py), [`rulings.toml`](../../tests/pg_regress/rulings.toml)) | Curated SQL and live PG 19 suites; [`rulings.toml`](../../tests/pg_regress/rulings.toml) catalogues intentional wire/cell diffs (zero stale rules, never masks `XX*`), `-- @tie-keys` normalizes ties, `-- @expect-error` marks intentional error tests |
| **`sql_oracle_harness`** ([`sql_oracle.rs`](../../crates/rizzdb-query/tests/diff/sql_oracle.rs)) | Seed-driven differential sweeps across storage layouts, checkpoints, `ALTER TABLE`, indexes, compaction, and adversarial SQL |
| **SQLancer & 4-way SQLsmith** ([`sqlancer_oracles.py`](../../scripts/sqlancer_oracles.py)) | *NoREC*, *TLP*, *DQE*, and *4-way compositional SQLsmith* comparing (1) optimized indexed plans, (2) unoptimized/no-index plans, (3) tight-memory forced spill, and (4) live PG 19 over `pgwire` |
| **Hermitage / Elle & `pg_isolation`** | MVCC Snapshot Isolation anomalies and concurrent DDL/DML schedules against PG semantics |
| **Drivers & ORMs** ([`test-pg-drivers.py`](../../scripts/test-pg-drivers.py), [`verify-orm-compat.py`](../../scripts/verify-orm-compat.py), [`verify-blackbox.py`](../../scripts/verify-blackbox.py)) | `psql`, `psycopg`, `sqlx`, SQLAlchemy, Alembic, Go `pgx/v5`, Drizzle, frozen held-out corpora ([`held_out/alembic`](../../tests/held_out/alembic), [`held_out/pgx`](../../tests/held_out/pgx), [`held_out_saas_analytics.sql`](../../tests/pg_regress/held_out_saas_analytics.sql)), and black-box fault handling |

### Memory, Spill, Failpoints, Fuzzing & Static Guardrails

<details>
<summary>Memory/OOM drift oracles, Type Agreement, resource-cap & fuzzing coverage gates</summary>

- **`CountingAlloc`, `MemoryDriftTracker` & `QueryAllocScope` (`rizzdb-core`):** Exact live/peak heap accounting with one-shot hard caps (`set_cap`), fail-at-*k*-th-alloc (`set_fail_after`), lock-free `allocated - reserved` watermarks, and `alloc_telemetry`.
- **Drift, OOM & calibration (`drift_oracle`, `oom_drift_oracle`, `slab_cache_bench`, `roaring_calibration`, `tls_calibration`):** `drift_oracle` verifies `O(N)` scaling (`N` vs. `4N`, `delta_tracked >= 0.75 * delta_actual`, zero post-drop leaks) under `CountingAlloc`; `oom_drift_oracle` tests fail-at-*k* OS OOM, `RetryAfterReclaiming`, Row + Column spill/DML, and TCP `pgwire` `53200` + `/metrics` untracked-byte bounds; `slab_cache_bench` stresses slab cache churn and `IoBatch`; calibration bounds wrapped `roaring` and `rustls`.
- **`OnIndex(k)` OOM & Cancel failpoints (`on_index_failpoints`, `on_index_pgwire`):** Step-by-step countdown failpoints across `k = 1..N` verifying zero panics, zero leaked reservations, bounded cancel latency, and strict `VERIFY` error classification.
- **Type & value agreement oracle (`rizzdb_core::result::check_type_agreement`, `type-oracle`):** Under `rizzdb-query`'s `testing` feature, every row-returning SQL entry describes on the same snapshot, checks column names/types and `DataType::admits` (`Column::push` also asserts `admits` under `type-oracle`), and cross-checks `rizzdb_sql::bind` with `check_final_types` (`TypeAgreementError`/`AgreementError`).
- **`spill_oracle_harness`, `ltm-oracle` & `resource-cap` ([`crates/rizzdb-bench/tests/resource/`](../../crates/rizzdb-bench/tests/resource/)):** Verifies spilled execution matches in-memory results with zero leaks (including larger-than-memory datasets in `ltm-oracle`). `resource-cap` runs under `CountingAlloc` (8 MiB query pool, 1 s timeout, 16 MiB engine budget, 2 MiB thread stack, 48 MiB hard cap = 6× pool) across pinned reproducers + 400 generated wide-row/deep-expr/nested-derived cases per seed × 4 seeds (row + column) in crash-isolated child processes, failing with a one-line `RIZZDB_SEED=... RIZZDB_RESOURCE_CASE=...` reproducer (`RIZZDB_RESOURCE_UNCAPPED` / `RIZZDB_RESOURCE_SQL` for ad-hoc profiling).
- **`cargo-fuzz` ([`fuzz/`](../../fuzz/), [`fuzz-smoke.py`](../../scripts/fuzz-smoke.py), [`fuzz-weekly.yml`](../../.github/workflows/fuzz-weekly.yml)):** Coverage-guided libFuzzer targets across SQL, `pgwire`, `core`, WAL, manifest, `.run`, `.seg`, `.blb`, and spill formats with an `llvm-cov` coverage gate (`fuzz-smoke.py --check-coverage`) verifying corpora penetrate past header/CRC gates.
- **Static guardrails & test strength:** `cargo xtask check-disallowed` and `cargo xtask health --check` enforce `unsafe` confinement, deterministic seams, [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md) memory rules, DAG direction, structural ratchets, and dynamic `syn`-based `DataType`/SQL-clause semantic coverage ([`oracle_cov.rs`](../../tools/xtask/src/health/oracle_cov.rs)) across [`fuzz_core_parsers`](../../crates/rizzdb-txn/src/testing/fuzz.rs), [`sql_structured_type_fixture`](../../crates/rizzdb/src/testing.rs), [`sql_oracle_type_fixture`](../../crates/rizzdb-query/tests/sql_oracle_harness/mod.rs), [`spill_oracle_type_fixture`](../../crates/rizzdb-query/tests/spill_oracle_harness/mod.rs), and [`sqlancer_oracles.py`](../../scripts/sqlancer_oracles.py); [`test-strength-weekly.yml`](../../.github/workflows/test-strength-weekly.yml) runs on-demand `llvm-cov --branch` and `cargo-mutants`.

</details>

---

## 3. Everyday Commands & Reproduction

```bash
# Fast iteration on one crate
cargo nextest run -p rizzdb-txn --profile ci
cargo clippy -p rizzdb-txn --all-targets
cargo xtask check-disallowed && cargo xtask health --check

# Local push gate (1:1 with ci.yml; `--changed [--since REF]` scopes to affected crates/smokes; split cold builds with --build-only / --no-build)
scripts/check-closeout.py --pre-push --changed
scripts/check-closeout.py --pre-push

# Deeper local verification
scripts/check-closeout.py --pre-nightly       # slow + column fast + lsm-tiny + drift_oracle + alloc_telemetry
scripts/check-closeout.py --differentials     # release [profile.differentials] oracles
scripts/check-closeout.py                     # full local matrix (loom, shuttle, doctests)
scripts/check-scripts.py                      # required when scripts/ changes

# Offline CBMC formal verification (install once: `cargo install --locked kani-verifier --version 0.69.0 && cargo kani setup`)
scripts/check-kani.py --timeout 300           # all Kani crates with process-group cleanup
scripts/check-kani.py --crates rizzdb-core,rizzdb-lsm,rizzdb-server

# Reproducing failures (exact seed, storage/flush mode, memory, concurrency)
RIZZDB_SEED=<seed> cargo nextest run <test_name>
RIZZDB_STORAGE=column RIZZDB_LSM_TINY=1 cargo nextest run --cargo-profile release-checked <test_name>
cargo nextest run -p rizzdb-bench --test drift_oracle --cargo-profile release-checked
RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p <crate> --release --lib loom_<test>
RIZZDB_SEED=<seed> RUSTFLAGS="--cfg shuttle" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib <test>
```

Set `CARGO_PROFILE_DEV_DEBUG=line-tables-only` (or `2`) when attaching a debugger (`[profile.dev]` defaults to `debug = 0`). Targeted scripts: `(cd demo/web && npm run check)`, [`scripts/verify-pg-compat.py`](../../scripts/verify-pg-compat.py), [`scripts/verify-orm-compat.py`](../../scripts/verify-orm-compat.py), [`scripts/verify-blackbox.py`](../../scripts/verify-blackbox.py), [`scripts/fuzz-smoke.py`](../../scripts/fuzz-smoke.py), [`scripts/real-fs-crash.py`](../../scripts/real-fs-crash.py), [`scripts/bench-smoke.py`](../../scripts/bench-smoke.py), [`scripts/oracle-at.py`](../../scripts/oracle-at.py).

---

## 4. Checklist When Adding Tests

1. **Pick the cheapest tier with real signal:** unit / `crates/<crate>/tests/fast/` / `crates/<crate>/tests/suite/` under `1 s` (`5 s` CI kill); multi-storage sweeps in `crates/<crate>/tests/diff/`; heavy crash/stress loops in `crates/<crate>/tests/slow/`.
2. **Use grouped binaries** (`crates/<crate>/tests/<tier>/main.rs`) to avoid link overhead; reserve standalone `tests/*.rs` binaries for `#[global_allocator]` bounds. Prefer `crates/<crate>/tests/fast/` over `src/` for black-box tests.
3. **Use `SimVfs`, `SimClock`, and `rizzdb_seed`** (`for_each_seed`, `history_seeds`, `proptest_config`) — never wall-clock sleeps.
4. **Use `shuttle` for engine concurrency** and `loom` (with `LoomVfs`, never `SimVfs`) for small lock-free state machines.
5. **Keep [`scripts/tests/`](../../scripts/tests/) fast and in-process** (call `module.main(argv)` with mocks).
6. **Keep push-CI and `--pre-nightly` `nextest` steps unified under `--workspace`:** filter with `-E 'package(...) & ...'` instead of `-p <crate>` (which drops `rizzdb-server`'s `rustix` features and forces Cargo to recompile workspace crates), and keep any new no-dev binary inside the single `build runtime bins` step (enforced by [`scripts/tests/check_closeout_test.py`](../../scripts/tests/check_closeout_test.py)).
