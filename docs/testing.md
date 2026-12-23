# Testing Architecture & Verification Guide

The hardest database defects—silent data loss after a crash, compaction corruption, isolation
anomalies, row/column/index divergence, unbounded decoder allocations, and wire-protocol
mismatches—are rarely caught by ordinary unit tests alone. RizzDB's verification stack is layered
around four principles:

## 1. Design Principles

1. **Determinism before real disks and wall clocks:** Most subsystem and recovery tests run over an
   in-memory virtual filesystem (`SimVfs`) and simulated clock (`SimClock`) with explicit
   `RIZZDB_SEED=<seed>` seeding. Fault injection (torn writes, crash-at-every-operation, I/O
   errors) executes in milliseconds and reproduces deterministically from a single printed seed.
2. **Independent oracles instead of self-referential assertions:** Rather than testing the engine
   only against hand-picked examples, RizzDB cross-checks behavior against independent reference
   models ([`tests/model`](../tests/model)), across storage engines (`reference` vs. `lsm` vs. `column`), across
   query equivalences (SQLancer TLP/NoREC/DQE), and against a live PostgreSQL 19 server and real
   drivers/ORMs.
3. **Two-speed verification (Fast push gate vs. Deep nightly matrix):** Everyday iteration and push
   CI stay fast and cheap in `dev` (`debug = 0`) with bounded randomized sampling and native
   `nextest` timeouts. Expensive multi-storage oracles, exhaustive crash loops, concurrency model
   checkers, fuzz smoke, live PostgreSQL 19 compatibility, and macOS smoke run in [`nightly.yml`](../.github/workflows/nightly.yml).
4. **Strict production/test feature isolation:** Fault-injection hooks, verification probes, and
   storage overrides (`RIZZDB_STORAGE`, `RIZZDB_LSM_TINY`) live behind opt-in `testing` / `verify`
   Cargo features. Production and benchmark measurement builds never compile test machinery.

---

## 2. Shared Foundations

| Component | Location | Why it exists |
| --- | --- | --- |
| **`SimVfs` & `SimClock`** | [`crates/rizzdb-sync`](../crates/rizzdb-sync), [`crates/rizzdb-log`](../crates/rizzdb-log) | Virtualizes file I/O, `fsync`, crash cut points, torn writes, and time so recovery/timeout tests run in milliseconds without OS flake. |
| **Deterministic seeding** | [`tests/seed/`](../tests/seed/) (`rizzdb-seed`) | Provides `for_each_seed`, `history_seeds`, and `proptest_config()`; `for_seeds_reproducing` prints a custom reproduce command for tests a plain `cargo nextest run` cannot run (`shuttle_command` for `--cfg shuttle` tests). Honors `RIZZDB_SEED=<seed>` for exact reproduction, and `RIZZDB_SEED_CAP` / `PROPTEST_CASES` to bound push-CI repetitions while keeping `fixed_seeds` and uncapped nightly sweeps. |
| **Reference DB model** | [`tests/model/`](../tests/model/) (`rizzdb-model`) | Simple sequential in-memory reference model implementing table/MVCC/transaction semantics as an independent oracle for randomized history and recovery tests. |
| **Type and value agreement oracle** | `rizzdb_core::result::check_type_agreement`, [`crates/rizzdb-query/src/sql/agreement.rs`](../crates/rizzdb-query/src/sql/agreement.rs) ([ADR-0084](adr/0084-type-and-value-agreement-oracle-in-testing.md)) | Under `rizzdb-query`'s `testing` feature every statement that returns rows is described first and its result checked against the description (column names and types, every value admitted by its type, decimal scale included); `Column::push` checks `admits` in release builds too (`rizzdb-core`'s `type-oracle`). Every SQL test, SLT, differential and fuzz run is under it; a disagreement panics with the SQL. |
| **Resource oracle** | [`crates/rizzdb-bench/tests/resource/`](../crates/rizzdb-bench/tests/resource/) ([ADR-0085](adr/0085-resource-oracle-generated-statements-under-a.md)) | Pinned reproducers and generated statements (wide rows, long conjunctions, nested derived tables, deep and wide expressions, inputs far larger than the pool) on row and column storage, each in a child process under a hard allocator cap (the heap at its start plus 6× the 8 MiB query pool) and a 1 s timeout, on a 2 MiB stack. A crash, an allocation past the cap or a statement more than 2 s late is a finding with a one-line reproduction (`RIZZDB_SEED=… RIZZDB_RESOURCE_CASE=…`); `RIZZDB_RESOURCE_UNCAPPED` / `RIZZDB_RESOURCE_SQL` measure a case or a statement of one's own. Default profile ([`nightly.yml`](../.github/workflows/nightly.yml)), run alone. |
| **Oracle on any commit** | [`scripts/oracle-at.py`](../scripts/oracle-at.py) | Runs the type or resource oracle's current tests on given commits: a detached worktree and its own `CARGO_TARGET_DIR` per commit under `~/.cache/rizzdb-oracle-at/`, the oracle's wiring (its introducing commit's diff) applied with `git apply --3way` where the commit predates it, its own files copied from `--oracle-rev`, then a build and one run per `--seeds` value. Prints the findings per commit and how many are gone, new or on both between consecutive commits; a wiring that does not apply is reported for that commit. Example: `scripts/oracle-at.py resource <fix>^ <fix> --seeds 2`. |
| **`testing` / `verify` feature gates** | `Cargo.toml` in [`exec`](../crates/rizzdb-exec/Cargo.toml), [`index`](../crates/rizzdb-index/Cargo.toml), [`log`](../crates/rizzdb-log/Cargo.toml), [`lsm`](../crates/rizzdb-lsm/Cargo.toml), [`txn`](../crates/rizzdb-txn/Cargo.toml), [`query`](../crates/rizzdb-query/Cargo.toml), [`bench`](../crates/rizzdb-bench/Cargo.toml) | Self-`dev-dependencies` enable `testing` (or `verify` on `rizzdb-bench`) only for tests. Every crate's tests built alone (`-p <crate>`) enable the `testing` (or `rizzdb-core`'s `type-oracle`) feature of each workspace crate they build, through their own `testing` chain or a dev-dependency, so a per-crate reproduce runs the same oracles as `--workspace`; `cargo xtask check-disallowed` checks it with `cargo tree -p` per crate. `cargo clippy --workspace --lib --bins`, `cargo check -p rizzdb --no-default-features`, and [`scripts/check-bench-plain.py`](../scripts/check-bench-plain.py) prove production and benchmark binaries compile and run cleanly with `testing: off`. |
| **Unified `dev` / `test` profile** | [`Cargo.toml`](../Cargo.toml) (`[profile.dev]`) | Sets `debug = 0` (panic/assert locations remain exact via `#[track_caller]`) and `opt-level = 0` on large third-party crates (`rustls`, `ring`, `zerocopy`, `proptest`, `ureq`), keeping `opt-level = 2` only on hot runtime/lexer crates (`roaring`, `crc-fast`, `rand_chacha`, `chacha20`, `serde_json`, `proc-macro2`, `xtask`). Keeping `[profile.test]` identical to `[profile.dev]` avoids double-compiling workspace crates across `doctests` and `nextest`. |

---

## 3. Verification Layers

### Layer 1 — Fast Tier (Every Push & Local Pre-Push)
Runs via [`.config/nextest.toml`](../.config/nextest.toml) `[profile.ci]` (`slow-timeout`: warn at `1 s`, terminate at `5 s`),
with `PROPTEST_CASES=32` and `RIZZDB_SEED_CAP=1`.

| Suite | Location | What it covers & why |
| --- | --- | --- |
| **Unit tests** | `#[cfg(test)]` in `crates/*/src/` | Pure logic, binary codec round-trips, corruption rejection, planner/expression/type invariants, and white-box internals. |
| **Fast integration** | `crates/*/tests/fast/` | Grouped subsystem integration binaries over `SimVfs` + `SimClock` (recovery, WAL/manifest rules, LSM/index contracts, SQL execution). |
| **End-to-end suite** | `crates/*/tests/suite/` | Public `rizzdb` facade, `pgwire` protocol, `rizzdb-server`, `rizzdb-demo-shop` HTTP/OTel/admin lifecycles on minimal synthetic fixtures. |
| **SQL Logic Tests (SLT)** | [`crates/rizzdb-query/tests/slt/`](../crates/rizzdb-query/tests/slt/) | Declarative `.slt` SQL conformance scripts executed inside `rizzdb-query::fast` for broad SQL edge-case coverage with minimal boilerplate. |
| **Static & contract lints** | [`tools/xtask`](../tools/xtask), [`scripts/records.py`](../scripts/records.py), [`scripts/check-scripts.py`](../scripts/check-scripts.py) | Enforces `rustfmt`, `clippy -D warnings` (both `--all-targets` and `--lib --bins`), `rustdoc -D warnings`, Rust-token source lints (`unsafe`, lock ranks, `testing` gates, dependency direction), record integrity, and Python/shell lints. |

**Why grouped binaries?** In Rust, each top-level `tests/*.rs` file compiles and links as a
separate binary. Grouping integration modules under `tests/fast/main.rs`, `tests/suite/main.rs`,
`tests/diff/main.rs`, and `tests/slow/main.rs` keeps link times small and lets push CI pass explicit
`--test` targets (`fast`, `suite`, `sim_pages`, `block_charge`, `chunked_memory_bound`) so Cargo
never compiles or links the skipped `diff`, `slow`, or `column_scan` binaries on push.

### Layer 2 — Oracles, Differentials & Storage-Mode Matrices (Nightly & Closeout)

| Suite | Location | What it covers & why |
| --- | --- | --- |
| **Multi-storage & model differentials** | `crates/*/tests/diff/`, unit `mod diff`, [`crates/rizzdb-query/tests/sql_oracle_harness/`](../crates/rizzdb-query/tests/sql_oracle_harness/) | Randomized operation histories and SQL queries compared across `reference`, `lsm`, `column`, and `rizzdb-model`. Catches subtle divergence between storage layouts, index fast-paths, and full scans. |
| **Spill-equivalence & `MemoryManager` oracle** | [`crates/rizzdb-query/tests/spill_oracle_harness/`](../crates/rizzdb-query/tests/spill_oracle_harness/), [`tests/fast/spill_oracle_smoke.rs`](../crates/rizzdb-query/tests/fast/spill_oracle_smoke.rs), [`tests/diff/spill_oracle.rs`](../crates/rizzdb-query/tests/diff/spill_oracle.rs) | Runs randomized SQL (`ORDER BY`, `GROUP BY`, `DISTINCT`, `JOIN`, wide rows, out-of-row `.blb` blobs) under generous in-memory vs. tight spill-forcing budgets across row and column storage, enforcing identical results, zero leaked spill files, and zero leaked `MemoryManager` reservations. |
| **Stateful shrinking & metamorphic suites** | [`crates/rizzdb-txn/tests/fast/stateful_sequence.rs`](../crates/rizzdb-txn/tests/fast/stateful_sequence.rs), [`crates/rizzdb-log/tests/suite/stateful_recovery.rs`](../crates/rizzdb-log/tests/suite/stateful_recovery.rs), [`crates/rizzdb-txn/tests/fast/metamorphic_smoke.rs`](../crates/rizzdb-txn/tests/fast/metamorphic_smoke.rs), [`crates/rizzdb-txn/tests/diff/stateful_metamorphic.rs`](../crates/rizzdb-txn/tests/diff/stateful_metamorphic.rs) | Shrinking `proptest` operation sequences with crash/reopen and chunked/blob writes checked against `rizzdb-model`, plus Pebble-style configuration-permutation metamorphic tests (memtable/run sizes, blob thresholds, cache shares, sync modes, row vs. column storage). |
| **Release differentials (`[profile.differentials]`)** | `scripts/check-closeout.py --differentials` ([`nightly.yml`](../.github/workflows/nightly.yml) `differentials`) | Runs `tests/diff/`, `rizzdb-txn::column_scan`, and unit `mod diff` under `--release` (`debug_assertions` compiled out) so correctness is proven purely by end-to-end oracles without relying on debug assertions. |
| **Full uncapped `release-checked` suite** | [`nightly.yml`](../.github/workflows/nightly.yml) (`full`, `lsm-tiny`, `storage-column`) | Runs the entire workspace uncapped (full 256 proptest cases, all seeds, `tests/diff/`, `tests/slow/`) under `--cargo-profile release-checked` (`opt-level = 3`, `debug-assertions = true`, `overflow-checks = true`) — giving release execution speed while keeping every internal invariant active. `lsm-tiny` (`RIZZDB_LSM_TINY=1`) forces aggressive 4 KiB memtable flushes and L0 compactions; `storage-column` (`RIZZDB_STORAGE=column`) flips default table storage to column-primary across all storage-dependent crates. |

### Layer 3 — Concurrency, Simulation, Faults, Sanitizers & Memory Bounds

| Suite | Location | What it covers & why |
| --- | --- | --- |
| **Whole-engine deterministic simulator** | [`crates/rizzdb-bench/src/sim.rs`](../crates/rizzdb-bench/src/sim.rs) (`rizzdb-experiment sim`), [`crates/rizzdb-bench/tests/fast.rs`](../crates/rizzdb-bench/tests/fast.rs) (`whole_engine_sim_smoke`), [`nightly.yml`](../.github/workflows/nightly.yml) (`sim`), [`sim-weekly.yml`](../.github/workflows/sim-weekly.yml) | Runs swarm storage/index/blob/chunked-txn/FK/DDL/backup/IntraL0/fault profiles with `SimVfs::crash_with` (`Kill9`, `PowerLossDropUnsynced`, `PowerLossTornPrefix`, `PowerLossSparseSectors`) and `Engine::abort_without_shutdown`, checked against `rizzdb-model`, online `verify`, end-of-sweep coverage marks (`intra_l0_with_chunked`, `orphan_chunk_txn_id_reused`, `backup_concurrent_with_chunked`), post-fault liveness, and delta-debugging minimization (`>= 1M` ops nightly, `>= 10M` ops weekly); every failure reproduces from one `RIZZDB_SEED=` / `--first-seed`. |
| **Loom** | `loom_*` in `rizzdb-{log,store,txn,lsm,index}` (`--cfg loom --release`) | Exhaustively explores thread interleavings of small atomic/lock-free state machines (publication, handoffs, reader exclusion, `RowLockTable` upgrade/waiter/deadlock states) where OS thread tests would miss rare reorderings. **Do not use `SimVfs` inside `#[cfg(loom)]` models:** `SimVfs` uses `std::sync::Mutex` under `--cfg loom`, which mutates file state outside Loom's causal graph and triggers spurious Store-Load reorderings on adjacent atomics; use the shared `rizzdb_log::testing::LoomVfs` helper instead. |
| **Shuttle** | `shuttle_*` in `rizzdb-txn` (`--cfg shuttle --release`) | Runs deterministic probabilistic concurrency testing (PCT) schedules directly over production `EngineInner` + `SimVfs` (MVCC FCW/GC, `RowLockTable`, `bulk_load`, online `backup`, `DROP INDEX` vs. compaction, blob GC, chunked txns, metadata cache eviction, `Engine::close`). Prefer Shuttle over sleep-based OS-thread tests for engine-level concurrency.<br>**Seeded simulation (`SimExecutor`):** one seed schedules every background task (`Maintenance::Executor`), every driver (`spawn_driver`) and simulated time (a `SimClock` moved only when no fiber can run), for long histories checked against a commit-order model and crash images (`shuttle_sim_*`); engine code blocks only on `rizzdb_sync::sync` primitives so it yields to the schedule. Reproduce: `RIZZDB_SEED=<seed> RUSTFLAGS="--cfg shuttle" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib <test>`. |
| **Hostile-environment & online/offline verification** | [`crates/rizzdb-txn/tests/fast/hostile_env.rs`](../crates/rizzdb-txn/tests/fast/hostile_env.rs), [`crates/rizzdb-txn/tests/fast/verify_scrub.rs`](../crates/rizzdb-txn/tests/fast/verify_scrub.rs), [`crates/rizzdb-txn/tests/fast/real_fs_durability.rs`](../crates/rizzdb-txn/tests/fast/real_fs_durability.rs), [`crates/rizzdb-server/tests/suite/pgwire_vortex.rs`](../crates/rizzdb-server/tests/suite/pgwire_vortex.rs) | Deterministic tests for bounded allocation failure, `EMFILE` fd exhaustion, slow I/O, clock jumps, read-only online `Database::verify` and strictly non-mutating offline `verify_offline` (`chmod -R a-w`), background scrubbing, real-FS `fsync`/`sync_dir` durability, and Vortex-style multi-session `pgwire` framing/backpressure/`CancelRequest`/session state-machine oracle tests. |
| **Sanitizers & Miri** | [`.config/nextest.toml`](../.config/nextest.toml) `[profile.sanitizer]`, [`nightly.yml`](../.github/workflows/nightly.yml) (`sanitizers-asan`, `sanitizers-tsan`, `miri`) | Runs nightly ASan/LSan (`-Zsanitizer=address`, `detect_leaks=1`) and TSan (`-Zsanitizer=thread -Zbuild-std`, `halt_on_error=1`) over `rizzdb-store`, `rizzdb-lsm`, `rizzdb-exec`, `rizzdb-txn`, and `rizzdb-server` (`release-checked`), plus Miri on `CountingAlloc` ([`crates/rizzdb-bench/src/peak.rs`](../crates/rizzdb-bench/src/peak.rs), the sole `unsafe` impl under [ADR-0028](adr/0028-counting-allocator-for-rizzdb-memory.md)). |
| **Custom-allocator memory bounds** | Top-level [`backfill_memory.rs`](../crates/rizzdb-bench/tests/backfill_memory.rs), [`capture_bound.rs`](../crates/rizzdb-bench/tests/capture_bound.rs), [`block_charge.rs`](../crates/rizzdb-lsm/tests/block_charge.rs), [`sim_pages.rs`](../crates/rizzdb-log/tests/sim_pages.rs), [`column_scan.rs`](../crates/rizzdb-txn/tests/column_scan.rs) | Standalone binaries that install `stats_alloc` as `#[global_allocator]` to prove strict bounded-memory invariants (cannot share a binary with other tests because Rust allows only one global allocator per binary). SQL memory-budget tests need distinct payloads well past `FREE_BYTES` (256 KiB): a query's first bytes are never charged and repeated `Text` values are dictionary-encoded, so small or identical rows pass without exercising the pool. |
| **Exhaustive crash & real-FS campaigns** | `crates/*/tests/slow/`, `mod slow`, `slow_*`, [`scripts/crash-campaign.py`](../scripts/crash-campaign.py) ([`crash-campaign.yml`](../.github/workflows/crash-campaign.yml)), [`scripts/real-fs-crash.py`](../scripts/real-fs-crash.py) ([`nightly.yml`](../.github/workflows/nightly.yml) `real-fs-crash`) | Crash-at-every-operation loops, bit-flip sweeps, 300-run simulated crash campaigns, and `>= 1,000` real-FS `SIGKILL` (`kill -9`) + LazyFS unsynced page-cache-drop crash/recovery cycles (including multi-row out-of-row `.blb` transactions, FK child tables, DDL, and online `BACKUP TO`) against a live `rizzdb-server` checking 0 lost acknowledged commits and clean `rizzdb-server verify --json`. |
| **Branch coverage & mutation strength** | [`scripts/test-strength.py`](../scripts/test-strength.py), [`.github/workflows/test-strength-weekly.yml`](../.github/workflows/test-strength-weekly.yml) | Weekly `cargo +nightly llvm-cov nextest --branch` coverage summary across `rizzdb-{log,lsm,store,exec,txn}` (highlighting recovery, durability, and spill files) and scoped `cargo-mutants` kill-rate measurement. |

### Layer 4 — Wire & On-Disk Decoders (Fuzz Corpus, Smoke & Continuous Fuzzing)

| Suite | Location | What it covers & why |
| --- | --- | --- |
| **Decoder & structured SQL fuzz targets** | [`fuzz/`](../fuzz/) (12 `cargo-fuzz` targets + committed [`fuzz/corpus/`](../fuzz/corpus/)), [`scripts/fuzz-smoke.py`](../scripts/fuzz-smoke.py), [`fuzz-weekly.yml`](../.github/workflows/fuzz-weekly.yml) | Covers `sql_frontend`, `sql_structured` (`arbitrary` AST/statement generator), `pgwire_protocol`, `http_request`, `lsm_run`, `fts_decoder`, `jbm_decoder`, `idx_decoder`, `wal_decoder`, `manifest_decoder` (with index segments and blobs), `blob_decoder`, and `spill_decoder` against panics, assertion failures, and OOMs. [`nightly.yml`](../.github/workflows/nightly.yml) runs `fuzz-smoke.py` (5 s/target corpus replay + mutation smoke + [`fuzz/Cargo.toml`](../fuzz/Cargo.toml) type-check); [`fuzz-weekly.yml`](../.github/workflows/fuzz-weekly.yml) runs sharded coverage-guided `libFuzzer` + ASan campaigns with `cargo fuzz cmin` corpus minimization and `llvm-cov` reports. |

### Layer 5 — Real-World PostgreSQL Compatibility & Cross-OS

| Suite | Location | What it covers & why |
| --- | --- | --- |
| **Live PostgreSQL 19 differential & isolation** | [`scripts/verify-pg-compat.py`](../scripts/verify-pg-compat.py), [`tests/pg_regress/`](../tests/pg_regress/), [`tests/pg_isolation/`](../tests/pg_isolation/), [`scripts/sqlancer_oracles.py`](../scripts/sqlancer_oracles.py), [`hermitage_elle.py`](../scripts/hermitage_elle.py), [`pg_regress_runner.py`](../scripts/pg_regress_runner.py), [`pg_isolation_runner.py`](../scripts/pg_isolation_runner.py) | Launches a real PostgreSQL 19 server alongside `rizzdb-server` (built with `--features type-oracle` and run with fixed + `GITHUB_RUN_NUMBER`-rotating seeds in nightly CI) and enforces 0 failures with strict `INT`/`DEC`/`FLT` typing and wire OID checks across curated `pg_regress` (42 files incl. Tiny TPC-H), seed-reproducible SQLancer TLP/NoREC/DQE + 4-way (`PG19`/`row`/`row+idx`/`column+idx`), SQLsmith, `negative-diff` (non-literal/`$1` coercion, arity mismatches, DDL dependency graphs, parser keyword traps), Hermitage + Elle (incl. `DELETE`/`COPY`/`SIGKILL`) + `pg_isolation` (10 specs), and `pgwire` binary/`25P02`/`SQLSTATE` parity. |
| **Black-box server scenarios** | [`scripts/verify-blackbox.py`](../scripts/verify-blackbox.py) | Each scenario starts its own `rizzdb-server` process and checks an outcome independent of host speed: accepting again after file-descriptor exhaustion, RSS bounds for an unterminated `COPY` row and for statements built to exceed the memory limit or run forever, no rows left by a failed `COPY`, `DROP`/`TRUNCATE` whole after `SIGKILL`, `UNIQUE` backfill with restart, an insert beside an archive-and-`TRUNCATE` transaction, one-byte corruption of every file kind (row and column) never returning other data, strictly read-only `rizzdb-server verify` on `chmod -R a-w` snapshots plus negative corruption-detection matrix (`manifest`/`WAL`/`.run`/`.seg`/`.blb`), and no acknowledged row lost on a full file system (`enospc`, root or passwordless `sudo`, else SKIPPED). About a minute. |
| **Real PostgreSQL drivers** | [`scripts/test-pg-drivers.py`](../scripts/test-pg-drivers.py) | End-to-end TCP and TLS (`sslmode=verify-full`) tests with real `psycopg` v3, `tokio-postgres`, and `sqlx` clients. |
| **ORM & client compatibility** | [`scripts/verify-orm-compat.py`](../scripts/verify-orm-compat.py) | Runs SQLAlchemy (upstream + ORM), Drizzle, `sqlx`, `psql 19`, and `psycopg` workloads against a live `rizzdb-server`. |
| **macOS smoke** | [`macos-smoke.yml`](../.github/workflows/macos-smoke.yml) (`macos-smoke` on `macos-latest`, with `macos-smoke-retry` when GitHub cancels before runner acquisition) | Runs `rizzdb-server` and `rizzdb` fast suites on Darwin to catch Linux-only POSIX/socket assumptions (such as BSD inherited `O_NONBLOCK` on accepted sockets, `SO_RCVTIMEO`, and directory `flock`), decoupled from `nightly.yml` so GitHub macOS runner shortages never fail Linux closeout. |

---

## 4. CI Architecture & Everyday Commands

### GitHub Actions Workflows ([`.github/workflows/`](../.github/workflows/))

| Workflow | Trigger | Purpose |
| --- | --- | --- |
| **[`ci.yml`](../.github/workflows/ci.yml)** | Push to `main` (code/config paths) | Fast gate: `frontend` (`npm run check`) + `fast` (fmt, clippy `--all-targets` & `--lib --bins`, uncached `xtask`, `rustdoc --all-features`, `experimental` check, `records.py check`, scoped `nextest --profile ci`, `rizzdb-bench` bin-target unit tests, quick-scale `bench-smoke.py` self-test) + `cfg-checks` (`cargo check --cfg loom` / `--cfg shuttle` of the crates whose tests run under them) + `compat-smoke` (`scripts/compat-smoke.py --require`: `pg-regress` and `pgwire` against a live PostgreSQL 19, and the `sqlalchemy-upstream`, `sqlalchemy-orm` and `psycopg` ORM suites; about 15 s after the server build). |
| **[`nightly.yml`](../.github/workflows/nightly.yml)** | Daily cron + `workflow_dispatch` | Full Linux verification matrix. `build-artifacts` compiles the `release-checked` `cargo nextest archive` and `target/release-checked/rizzdb-server` **once**, then fans out to `full`, `lsm-tiny`, `storage-column`, `pg-drivers`, `blackbox`, `pg-compat`, `orm-compat`, and `real-fs-crash` (1,000 `SIGKILL` cycles + LazyFS) without duplicate compilation, alongside parallel `differentials`, `fuzz-smoke` (12 targets), `ltm-oracle` (`64 MiB` budget over `2,048 MiB` data), `sim` (`>= 1M` ops), `sanitizers-asan`, `sanitizers-tsan`, and `miri`. |
| **[`macos-smoke.yml`](../.github/workflows/macos-smoke.yml)** | Daily cron + `workflow_dispatch` | Dedicated Darwin/BSD socket, TLS, directory `flock`, and POSIX VFS smoke (`macos-latest`, with automatic runner-shortage retry); watch via `scripts/watch-ci.py --workflow macos-smoke.yml`. |
| **[`sim-weekly.yml`](../.github/workflows/sim-weekly.yml)** | Weekly / `workflow_dispatch` | `>= 10M`-op whole-engine deterministic simulation sweep (`100` seeds × `100,000` ops). |
| **[`fuzz-weekly.yml`](../.github/workflows/fuzz-weekly.yml)** | Weekly / `workflow_dispatch` | Sharded coverage-guided `cargo-fuzz` (libFuzzer + ASan) across all 12 targets with corpus minimization (`cmin`) and `llvm-cov` reports. |
| **[`test-strength-weekly.yml`](../.github/workflows/test-strength-weekly.yml)** | Weekly / `workflow_dispatch` | `cargo +nightly llvm-cov --branch` coverage summary and sharded `cargo-mutants` kill-rate reports across recovery, durability, storage, and spill files. |
| **[`crash-campaign.yml`](../.github/workflows/crash-campaign.yml)** | Weekly / `workflow_dispatch` | 300-run multi-seed `release-checked` crash recovery campaign ([`scripts/crash-campaign.py`](../scripts/crash-campaign.py)). |
| **[`scripts.yml`](../.github/workflows/scripts.yml)** | Push touching [`scripts/`](../scripts/) | Runs [`scripts/check-scripts.py`](../scripts/check-scripts.py) (`ruff`, `py_compile`, `bash -n`, `shellcheck`, and all [`scripts/tests/`](../scripts/tests/)). |
| **[`records.yml`](../.github/workflows/records.yml)** | Push touching [`docs/`](./) / records | Runs `scripts/records.py check`. |
| **[`deploy-demo.yml`](../.github/workflows/deploy-demo.yml)** | After green [`ci.yml`](../.github/workflows/ci.yml) on `main` / manual | Builds, smoke-tests, and deploys `rizzdb-demo-shop` to Cloud Run (or runs [`scripts/demo-measure.py`](../scripts/demo-measure.py)). |
| **[`scripts/bench-smoke.py`](../scripts/bench-smoke.py)** | Manual, same host | Release A/B of `oltp-embedded`, `fts-probe`, `eshop-analytics` and the `rizzdb-sqlbench` `items` suite ([`crates/rizzdb-bench/suites/items/`](../crates/rizzdb-bench/suites/items/)): both builds in interleaved rounds (`--baseline-bin-dir`) or `--save-baseline` / `--compare` JSON; a metric more than 10% slower (past its A/A delta with `--noise`), a changed `explain_*` plan or changed rows fail; `--scale quick` checks the script in seconds ([Measurements](development-process.md#measurements)). |
| **[`bench.yml`](../.github/workflows/bench.yml) / [`eshop-crossdb.yml`](../.github/workflows/eshop-crossdb.yml)** | Manual (`workflow_dispatch`) | Dedicated GCP benchmarks and cross-DB e-shop comparison (never run on production demo). |

### Everyday Commands

```bash
# 1. Fast iteration on a single crate while developing (clippy too: pre-push runs it)
cargo nextest run -p rizzdb-txn --profile ci
cargo clippy -p rizzdb-txn --all-targets
cargo xtask check-disallowed                         # source lints (e.g. `// lock:` on raw std locks); seconds
cargo xtask count-lines                              # production/support/test lines per crate; a test file under
                                                     # crates/*/src is named *tests.rs or *_loom.rs, or sits under
                                                     # tests/, loom_*/ or a test file's module directory

# 2. Local pre-push gate (1:1 parity with push ci.yml; auto-enables mold/lld on Linux x86_64 and
#    stages TMPDIR under /dev/shm when >= 512 MiB is free; to reuse its warm target/ cache from
#    direct cargo/nextest calls, set
#    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"; run
#    `scripts/setup-devbox.py` once on Debian/Ubuntu devboxes to install PostgreSQL 19, psql, and
#    psycopg/sqlalchemy/pytest so `compat-smoke` runs locally with zero skips)
scripts/setup-devbox.py --check || scripts/setup-devbox.py
scripts/check-closeout.py --pre-push && git push origin HEAD:main   # a failing check stops the push

# 3. Deeper local verification or full hosted matrix
scripts/check-closeout.py --pre-nightly              # slow tier + rizzdb-query::fast in column & lsm-tiny (release-checked; split cold builds with --build-only / --no-build)
scripts/check-closeout.py --differentials            # release [profile.differentials] oracles (or split with --build-only / --no-build)
scripts/check-closeout.py --lsm-tiny                 # RIZZDB_LSM_TINY=1 on rdeps(rizzdb-store), release-checked
scripts/check-closeout.py --storage-column           # RIZZDB_STORAGE=column on rdeps(rizzdb-store), release-checked
scripts/check-closeout.py                            # full local closeout matrix (incl. loom, shuttle, doctests, release)
gh workflow run nightly.yml                          # hosted full matrix (watch with `scripts/watch-ci.py --workflow nightly.yml`)
```

For targeted non-Rust checks:
- Python/tooling changes: [`scripts/check-scripts.py`](../scripts/check-scripts.py)
- Frontend changes: `(cd web && npm run check)`
- Live PG / driver / ORM / fuzz / real-FS / test-strength suites locally: [`scripts/verify-pg-compat.py`](../scripts/verify-pg-compat.py), [`scripts/test-pg-drivers.py`](../scripts/test-pg-drivers.py), `scripts/verify-blackbox.py --server-bin target/debug/rizzdb-server`, [`scripts/verify-orm-compat.py`](../scripts/verify-orm-compat.py), [`scripts/fuzz-smoke.py`](../scripts/fuzz-smoke.py), [`scripts/crash-campaign.py`](../scripts/crash-campaign.py), [`scripts/real-fs-crash.py`](../scripts/real-fs-crash.py), [`scripts/test-strength.py`](../scripts/test-strength.py).
- pgwire protocol or result-type changes: push CI runs [`scripts/compat-smoke.py`](../scripts/compat-smoke.py) (pg-regress, pgwire, SQLAlchemy, psycopg); run the full `scripts/verify-orm-compat.py --server-bin target/debug/rizzdb-server --require-all` (about a minute; needs `pip install "psycopg[binary]" sqlalchemy pytest`) and [`scripts/verify-pg-compat.py`](../scripts/verify-pg-compat.py) before pushing too: their other suites (TLP/4-way, isolation, SQLsmith, Drizzle, sqlx, psql) run only nightly.
- One `pg_regress` file against a local PostgreSQL: `scripts/verify-pg-compat.py --pg-regress-file <file> --pg-bin <dir> --expect-pg-major <n>` after `pip install "psycopg[binary]"`; `initdb` refuses root, so run it as an unprivileged user (`useradd`, `su`).
- Live PostgreSQL suites in a root shell (cloud sessions): create a throwaway user once (`useradd -m pgcheck`), install the Python clients for it, and run the script through `runuser -u pgcheck --`; give it the PostgreSQL 19 binaries (`--pg-bin /usr/lib/postgresql/19/bin`, from the PGDG apt repository). Against an older local server, `--expect-pg-major` must name it, and the version-specific `pg_regress` checks (FK `RESTRICT` SQLSTATE, `LEFT`/`RIGHT` with `INT_MIN` on 16) fail on the parent commit too: compare with the parent before reading them as regressions.
- Column-scan, row-cursor or SQL execution changes: run `scripts/check-closeout.py --differentials` before pushing. Pre-push runs only the `ci` profile, which excludes the release `mod diff` suites that pin the column scan's slice structure and fast paths.
- Milestone closeout & storage/index/cache-accounting changes: before triggering hosted [`nightly.yml`](../.github/workflows/nightly.yml), run `scripts/check-closeout.py --pre-nightly` (runs the `--no-fail-fast` slow-tier pass plus `rizzdb-query::fast` under `RIZZDB_STORAGE=column` and `RIZZDB_LSM_TINY=1` with `release-checked`) so nightly-only slow and storage-mode regressions surface locally in one pass.
- Per-statement memory measurements (the resource oracle, `rizzdb-memory`): set small block and row cache budgets and warm them first. The caches fill to their default budgets on first touch and otherwise dominate the heap a statement appears to add.
- SQL plan text (`EXPLAIN`, `EXPLAIN ANALYZE`) is also covered by the `rizzdb` facade crate: include `-p rizzdb` in targeted runs of `rizzdb-query`/`rizzdb-sql` changes.

---

## 5. Reproducing & Debugging Failures

- **Reproduce a randomized failure:**
  ```bash
  RIZZDB_SEED=<seed> cargo nextest run <test_name>
  ```
  `RIZZDB_SEED` always overrides `RIZZDB_SEED_CAP` and executes the exact failing seed/branch.
- **Reproduce storage-mode failures:** prepend `RIZZDB_STORAGE=column` or `RIZZDB_LSM_TINY=1`, or add `--cargo-profile release-checked` / `--release`.
- **Find where a statement holds memory:** run it against a release `rizzdb-server` and, once its RSS passes a threshold, take the connection thread's stack (`gdb -p <pid> -batch -ex "thread apply all bt"`); the frame that grows the buffer names the layer, faster than guessing from the code.
- **Attach a debugger with DWARF symbols:** `[profile.dev]` defaults to `debug = 0` for compile speed; override on demand with `CARGO_PROFILE_DEV_DEBUG=line-tables-only` (or `2`).
- **Find slow tests in `[profile.ci]`:**
  ```bash
  PROPTEST_CASES=32 RIZZDB_SEED_CAP=1 cargo nextest run --workspace --exclude rizzdb-bench \
    --lib --bins --test fast --test suite --test sim_pages --test block_charge \
    --test chunked_memory_bound --profile ci --status-level slow
  ```

---

## 6. Checklist for Adding New Tests

1. **Put the test in the cheapest tier that gives real signal:** deterministic unit / `tests/fast/` / `tests/suite/` tests stay well under `1 s` (`[profile.ci]` warns at `1 s` and kills at `5 s`); multi-storage sweeps go in `tests/diff/` (or unit `mod diff`); exhaustive crash/stress loops go in `tests/slow/` (or `mod slow` / `slow_*`).
2. **Add modules to existing grouped binaries** (`tests/fast/main.rs`, `tests/suite/main.rs`, `tests/diff/main.rs`, `tests/slow/main.rs`) rather than creating top-level `tests/*.rs` files—reserve standalone top-level binaries for `#[global_allocator]` memory-bound checks.
3. **Prefer `tests/fast/` over `src/` for black-box tests:** unit tests inside `crates/*/src/` recompile the entire library crate under `--test`; keeping black-box tests in `tests/fast/` speeds up incremental test edits.
4. **Use `SimVfs` and `SimClock`** instead of real disks and wall-clock sleeps whenever possible. When real disk (`StdVfs`) is necessary, pass `DatabaseConfig::embedded()` to avoid 64 MiB WAL preallocation.
5. **Make wall-clock tests independent of host speed:** never sleep and then assert that a background thread, the server or another connection has acted; poll the observable condition (a metric, a retried connect or statement) under a generous deadline (tens of seconds) and fail only when it passes. When a timeout under test can fire at more than one point (before the first row or mid-write), accept every bounded outcome and set a read timeout so a missed one fails instead of hanging. A `SimClock` ticker advances in steps large enough that a few scheduler slices cover the wait. Check a new test with the CPU oversubscribed (twice as many busy loops as cores beside `cargo nextest run --profile ci`).
6. **Use `rizzdb_seed` helpers** (`for_each_seed`, `history_seeds`, `proptest_config()`) for randomized tests so `RIZZDB_SEED=` reproduction and push-CI sampling work automatically.
7. **Keep one cheap case in `ci`, heavy sweeps in `diff`:** for multi-storage oracles (`reference`/`lsm`/`column`), keep a small deterministic case in `ci` and put full sweeps in `tests/diff/`.
8. **Prefer `shuttle` over OS threads** for engine-level concurrency tests; reserve `loom` for small lock-free/atomic components, and use `rizzdb_log::testing::LoomVfs` (never `SimVfs`) whenever a `#[cfg(loom)]` model needs an in-memory `Vfs`.
9. **Keep [`scripts/tests/`](../scripts/tests/) fast and in-process:** call `module.main(argv)` with mocks instead of spawning subprocesses per case ([`scripts/check-scripts.py`](../scripts/check-scripts.py) flags slow modules).
10. **Avoid hardcoding catalog IDs or data-only cache totals:** capture the `IndexId` returned by `create_index` (or look it up from the catalog) rather than assuming `IndexId::ZERO`/`IndexId::new(1)`, and do not assert exact data-only `BlockCache` byte counts when run metadata shares the same cache.
