# Testing Guide & Verification Budgets

RizzDB tests are organized by **signal-to-cost ratio**: fast deterministic checks run on every
push, while heavy randomized oracles, exhaustive crash loops, concurrency stress, and multi-profile
matrices run in the full closeout and nightly CI. Every new test must be written with its target
tier's time budget in mind.

## 1. Test Tiers & Placement Matrix

Choose the cheapest tier that provides the needed confidence. Do not place multi-second sweeps in
the fast tier when a small deterministic case gives the same fast regression signal and the heavy
oracle belongs in `diff`/`slow`.

| Tier | Where it lives | When it runs | Per-test budget | What belongs here |
| --- | --- | --- | --- | --- |
| **Unit** | `#[cfg(test)]` in `crates/*/src/` | `--pre-push`, `--fast`, `ci.yml`, `nightly.yml` | Typical `< 50 ms`, soft cap `< 1 s` | Pure logic, codec/format round-trips, edge cases, error paths, parser/planner/kernel unit invariants |
| **Fast integration** | `tests/fast/` (grouped binary) | `--pre-push`, `--fast`, `ci.yml`, `nightly.yml` | Typical `< 200 ms`, warn `1 s`, hard fail `5 s` | Subsystem integration over `SimVfs` + simulated clock, recovery rules, index/LSM contracts on small synthetic datasets |
| **End-to-end suite** | `tests/suite/` (grouped binary) | `--pre-push`, `--fast`, `ci.yml`, `nightly.yml` | Typical `< 500 ms`, warn `1 s`, hard fail `5 s` | Public facade, SQL, pgwire, HTTP/demo/OTel/events lifecycles using minimal synthetic schemas/fixtures |
| **Differential & oracle** | `tests/diff/` (grouped binary), unit `mod diff` (`test(/::diff::/)`), and custom-allocator `rizzdb-txn::column_scan` (`[profile.differentials]`) | Full `check-closeout.py`, `nightly.yml` (`full` + `differentials`) | Multi-second OK | Multi-storage (`lsm`/`column`) randomized oracles, model-vs-engine equivalence sweeps, shadow workload oracle, release differential checks |
| **Slow / stress / exhaustive** | `tests/slow/`, `mod slow`, or `slow_` prefix | Full `check-closeout.py`, `nightly.yml` (`full`, `lsm-tiny`, `storage-column`) | Multi-second OK | Exhaustive crash-at-every-operation loops, full-buffer bit-flip proptests, high-thread OS races, large-scale/memory-bound checks |
| **Loom** | `loom_*` unit tests (`--cfg loom --release`) | Full `check-closeout.py`, `nightly.yml` | Multi-second OK | Atomic publication, lock-free handoff, and reader-exclusion state-space models (`rizzdb-log`, `rizzdb-txn`, `rizzdb-lsm`, `rizzdb-index`) |
| **Shuttle** | `shuttle_*` unit tests (`--cfg shuttle --release`) | Full `check-closeout.py`, `nightly.yml` | Multi-second OK | Deterministic PCT scheduling directly over production `EngineInner` + `SimVfs` (MVCC FCW/GC, direct `bulk_load`, online `backup`, `DROP INDEX` vs. compaction, `Engine::close`) |
| **Crash campaign** | `scripts/crash-campaign.py` | At issue close when touching durability/recovery, `crash-campaign.yml` | Minutes | Randomized multi-seed crash/restart/fault-injection campaigns |
| **Live PG 19 compat** | `scripts/verify-pg-compat.py` | On demand & `nightly.yml` (`pg-compat`) | `< 1 min` | Curated `pg_regress` (32 files incl. Tiny TPC-H) differential, seed-reproducible TLP/NoREC/DQE + 4-way (`PG19`/`row`/`row+idx`/`column+idx`), `SQLsmith`, Hermitage + Elle + `pg_isolation` (7 specs), and `pgwire` binary/`25P02`/`SQLSTATE` parity against live PostgreSQL 19 |

### Multi-storage oracle rule
When a test checks the same randomized oracle across `reference`, `lsm`, and `column`:
- Keep one fast deterministic or `reference`-storage case in the `ci` profile for immediate push
  feedback.
- Keep the expensive `lsm` and `column` sweeps in `tests/diff/` (covered by `default`,
  `[profile.differentials]`, `RIZZDB_STORAGE=column`, and `nightly.yml`) rather than running all
  three storages on every push.

## 2. Target Time Budgets & Regression Guardrail

Budgets are anchored to a **2-vCPU cloud devbox with `mold`** (faster on 4+ vCPU laptops and GitHub
Actions runners with `rust-cache` + `mold`):

| Gate | Command | Warm target | Cold target (2 vCPU) | What it verifies |
| --- | --- | --- | --- | --- |
| **Changed-only (local)** | `scripts/check-closeout.py --changed` | **1–30 s** (crate-dependent) | — | Affected crates vs `origin/main` (`--base REF`) via `cargo metadata` reverse-deps (`fmt`, `records`, cached `xtask`, scoped `clippy` + `nextest (ci)`, plus `check-scripts.py` if `scripts/` changed; falls back to full `--pre-push` on root config edits) |
| **Pre-push** | `scripts/check-closeout.py --pre-push` | **≤ 75 s** | **≤ 5.5 min** (`330 s`) | `fmt`, `records check`, cached `xtask`, `clippy --all-targets`, `nextest (ci)` |
| **Fast closeout** | `scripts/check-closeout.py --fast` | **≤ 85 s** | **≤ 7.5 min** (`450 s`) | All CI `fast` Rust checks + `--no-default-features` + `doctests` + `nextest (ci)` |
| **CI fast job** | `.github/workflows/ci.yml` (`fast`) | — | **≤ 2 min** (4 vCPU + cache + `mold`) | Hosted fast gate on every push to `main` + JUnit timing budget check |
| **Full closeout** | `scripts/check-closeout.py` / `nightly.yml` | No hard local cap | — | Full uncapped matrix: per-crate checks, `rustdoc --all-features`, `loom`, `check-bench-plain`, `clippy --release`, `nextest --workspace` (`--cargo-profile release-checked` in `nightly.yml` `full`/`lsm-tiny`/`storage-column`), release differentials, `lsm-tiny`, `storage-column` |

On 2-vCPU cloud devboxes where the harness enforces a `600 s` per-command wall-clock cap, uncapped
debug `cargo nextest run --workspace` (`~18–20 min`) exceeds a single command budget. Run
`scripts/check-closeout.py --fast` and `scripts/check-closeout.py --differentials` (plus targeted
`loom` or per-package `nextest` sweeps as needed) locally, and delegate the full uncapped
`full`/`lsm-tiny`/`storage-column` matrices to hosted 4-vCPU `gh workflow run nightly.yml` (or
resume local `scripts/check-closeout.py --from STEP`). On minimal cloud workspaces, ensure any
preinstalled Rust/tooling directory (e.g., where `cargo-nextest` or `mold` is installed) is on
`PATH`, set a writable `UV_CACHE_DIR` (e.g., `/tmp/uv-cache`) if the default cache is read-only,
and always run `--profile ci` with the bounded push limits (`PROPTEST_CASES=32 RIZZDB_SEED_CAP=1`,
as set by `scripts/check-closeout.py`) without concurrent heavy recovery tests so CPU contention
does not trip the `5 s` per-test slow-timeout.

### Fast-tier randomized sampling vs. full sweeps
- On the fast push gate (`scripts/check-closeout.py --pre-push` / `--fast` and `.github/workflows/ci.yml`),
  `nextest (ci)` defaults to `PROPTEST_CASES=32` and `RIZZDB_SEED_CAP=1` (unless explicitly overridden
  by the caller). Every property test and `rizzdb_seed::for_each_seed` / `history_seeds` test still
  executes fresh randomized histories plus all `fixed_seeds`, without burning push latency on 256-case
  repetitions.
- Full `cargo nextest run --workspace`, full `scripts/check-closeout.py`, and `nightly.yml` run
  **uncapped** (full 256 proptest cases, full seed counts, and every excluded `diff`/`slow` test).
- `RIZZDB_SEED=<seed>` always takes precedence over `RIZZDB_SEED_CAP` for exact reproduction.

### Automated guardrails & drift rule
Verification times naturally creep upward as features and tests accumulate. Three automated layers
prevent silent drift:
1. **Per-test hard brake (`.config/nextest.toml` `[profile.ci]`):** `slow-timeout` warns at **`1 s`**
   and terminates/fails any test at **`5 s`**, writing `target/nextest/ci/junit.xml` on every run.
2. **Actionable post-run report (`scripts/check-closeout.py`):** after every `--changed`,
   `--pre-push`, or `--fast` run, `check-closeout.py` reads `target/nextest/ci/junit.xml` and lists
   every test `>= 1.0 s` with actionable next steps (optimize fixture, split, or move to
   `tests/diff` / `tests/slow`), alongside the warm/cold total wall-time budget notice.
3. **CI aggregate guardrail (`.github/workflows/ci.yml`):** `scripts/check-closeout.py --check-junit`
   posts the Top 10 slowest tests to `$GITHUB_STEP_SUMMARY`, emits `::warning::` on tests `>= 1.0 s`
   or CPU-slot sum `> 110 s`, and **fails CI** if total CPU-slot sum exceeds `160 s`.

**Treat budget drift as actionable friction:** whenever a local closeout run exceeds its target
budget, new tests `>= 1.0 s` appear in `ci`, or cold build time noticeably regresses, fix them if
they came from your change, or **log existing drift via `scripts/records.py suggest ISS-XXXX "..."`**
(with measured time and top culprit).

## 3. Writing Fast, High-Signal Tests

1. **Use grouped integration binaries — never add top-level `tests/*.rs` files** unless the test
   requires its own `#[global_allocator]` or standalone release differential binary. Each extra
   top-level binary adds a full link unit to every `nextest` run.
2. **Keep `[profile.dev]` and `[profile.test]` unified (`Cargo.toml`):** `[profile.dev]` sets
   `debug = 0` (inherited by `[profile.test]`; panic/assert `file:line:col` still reports via
   `#[track_caller]`, and `CARGO_PROFILE_DEV_DEBUG=line-tables-only` restores DWARF on demand),
   leaves large cold-path dependencies at `opt-level = 0`, and keeps `opt-level = 2` only on the
   small runtime/lexer hot crates (`roaring`, `crc-fast`, `rand_chacha`, `chacha20`, `serde_json`,
   `proc-macro2`, `xtask`). Do not diverge `[profile.test]` from `[profile.dev]`, or cold runs
   (`doctests` + `nextest`) will compile workspace crates twice.
3. **Prefer `SimVfs` and simulated time over real disks and wall-clock sleeps:** deterministic
   simulation runs in milliseconds and reproduces with `RIZZDB_SEED=<seed>`. When a test must use
   real disk (`StdVfs`), pass `DatabaseConfig::embedded()` instead of `DatabaseConfig::default()`
   to avoid 64 MiB WAL preallocation.
4. **Right-size test inputs:** use small synthetic row counts, small memtable/segment sizes, and
   minimal fixtures (`Scale::Tiny` in `rizzdb-demo-shop`) in unit/`fast`/`suite` tests. Never seed
   a full demo or benchmark catalog inside a fast-tier test when a small fixture tests the same
   code path.
5. **Use `rizzdb_seed` helpers for randomized tests:** use `rizzdb_seed::for_each_seed` /
   `history_seeds` and `rizzdb_seed::proptest_config()` so tests automatically respect
   `RIZZDB_SEED` reproduction and fast-tier `RIZZDB_SEED_CAP` / `PROPTEST_CASES` sampling.
6. **Keep Python script tests (`scripts/tests/`) fast and in-process:** call `module.main(argv)`
   in-process with `unittest.mock` / `redirect_stdout` instead of spawning Python subprocesses per
   case, and keep subprocess/HTTP integration checks to the minimal smoke case (using
   `poll_interval=0.005` on test HTTP servers). `scripts/check-scripts.py` flags modules `>= 1.0 s`.
7. **Check your test's runtime before pushing:** run the new test with `cargo nextest run <test>`
   and verify it finishes well under `1 s` if it lands in the `ci` profile. If it legitimately
   needs multi-second work, put it in `tests/diff/` or `tests/slow/` (or prefix `slow_` / `mod
   slow`) from the start instead of letting it slow down every push.
8. **Use a fast linker locally when available:** `scripts/check-closeout.py` automatically enables
   `mold` or `lld` on Linux `x86_64` if installed and `RUSTFLAGS` is unset (never hardcode a linker
   in `.cargo/config.toml`).

## 4. Finding Slow Tests

Both `default` and `ci` profiles write JUnit timing files (`target/nextest/<profile>/junit.xml`).
To inspect the slowest tests in the `ci` profile:

```bash
PROPTEST_CASES=32 RIZZDB_SEED_CAP=1 cargo nextest run --workspace --exclude rizzdb-bench --profile ci --status-level slow
scripts/check-closeout.py --check-junit
```

Look for any test consistently above `1 s` in `ci`: either tighten its fixture/iteration count
without losing edge-case coverage, or move heavy randomized/exhaustive checks to `tests/diff/` or
`tests/slow/` (so they stay covered by `default` and `nightly.yml`).
