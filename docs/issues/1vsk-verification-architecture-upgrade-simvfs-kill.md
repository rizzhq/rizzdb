---
id: ISS-1vsk
title: "Verification architecture upgrade (SimVfs kill-mode, server/PG19 oracles) and documentation truthfulness"
status: done
priority: P1
milestone: MS-0042
depends: [ISS-0yxa, ISS-p1va, ISS-4vcv, ISS-20c3, ISS-9h31, ISS-3h51, ISS-j2xw, ISS-0n4r, ISS-0qh3]
created: 2026-12-22
closed: 2026-12-22
---

# ISS-1vsk — Verification architecture upgrade (SimVfs kill-mode, server/PG19 oracles) and documentation truthfulness

## Goal

Addresses findings 16, 17, 18, 19, 20, 23, 24, and 27 (docs) of the
[2026-12-21 review](../reviews/2026-12-21-claude.md) and closes every systematic blind spot
discovered in our testing architecture audit:

1. **Fix `SimVfs` crash model & live-engine crash snapshots (TigerBeetle `storage.zig` + RocksDB `db_crashtest` pattern):**
   - Add `CrashMode::{Kill9, PowerLossDropUnsynced, PowerLossTornPrefix, PowerLossSparseSectors}`
     to `SimVfs::crash_with(seed, mode)` (`crates/rizzdb-log/src/sim.rs`) so process-kill intact
     page-cache crashes (which produce orphan `KIND_TXN_CHUNK` frames and dirty-memtable mid-commit
     states instead of 2^-6000 sector survival) are routinely tested.
   - Add `Engine::abort_without_shutdown()` (under `testing`) and fix `stateful_sequence.rs:330`,
     `metamorphic_harness/mod.rs:494`, and `shuttle_tests.rs:929` where `drop(engine)` ran clean
     `shut_down()` *before* `vfs.crash()`.
2. **Upgrade `sim.rs` with chunked/FK/DDL/backup/IntraL0 ops + TigerBeetle coverage marks:**
   - Extend `crates/rizzdb-bench/src/sim.rs` with concurrent chunked commits on dirty memtables,
     child-table FKs, DDL interleaved with chunked writes, concurrent `BACKUP`, `IntraL0` trigger,
     and `Kill9Restart` + immediate post-restart chunked commits (`txn_id` reuse).
   - Add end-of-sweep coverage-mark assertions (inspired by `refs/tigerbeetle/src/testing/marks.zig`)
     requiring `intra_l0_with_chunked > 0`, `orphan_chunk_txn_id_reused > 0`, and
     `backup_concurrent_with_chunked > 0`.
3. **Server-level `pgwire` stateful protocol & session oracle (TigerBeetle Vortex pattern):**
   - Add a multi-session randomized protocol/session state-machine test against live `rizzdb-server`
     verifying wire framing grammar under TCP backpressure + `CancelRequest`, `COPY TO STDOUT`
     mid-stream errors, unknown tags, invalid UTF-8, and concurrent `BEGIN`/`SAVEPOINT`/`COPY`/
     `UPDATE`/`DELETE`/retry histories against a reference model.
   - Add read-only (`chmod -R a-w`) and negative corruption-detection matrix tests for
     `rizzdb-server verify` in `scripts/verify-blackbox.py`, and add chunked/FK/backup/DDL
     workloads to `scripts/real-fs-crash.py`.
4. **Upgrade PG19 differential, `type-oracle`, `pg_isolation`, and CI workflows:**
   - In `scripts/verify-pg-compat.py`: stop collapsing `int`/`Decimal`/`float` into `"NUM"` in
     `norm_val()`, compare `cur.description` wire OIDs against PG19, and add a **Negative /
     Error-Parity PG19 Differential Generator** covering (a) non-literal expressions & `$1` params
     into `UUID`/`ARRAY`/`DECIMAL(p,s)`, (b) `UNION`/`VALUES`/`INSERT SELECT`/subquery arity,
     (c) randomized DDL dependency sequences (`TABLE`/`COLUMN`/`VIEW`/`SEQUENCE`, `RESTRICT`/
     `CASCADE`), and (d) parser alias keyword traps.
   - Expand `tests/pg_isolation/` (ADR-0082 retry + `SAVEPOINT` + `COPY` + `DELETE`, lock upgrade +
     cancel) and add `DELETE`/`COPY` to `scripts/hermitage_elle.py`.
   - In `.github/workflows/nightly.yml`: build `rizzdb-server` with `--features type-oracle` for
     `pg-compat`, rotate seeds by `GITHUB_RUN_NUMBER` (1 fixed + 1 rotating), pin
     `actions/cache` by SHA in `fuzz-weekly.yml`, fix `test-strength-weekly.yml` (remove `|| true`,
     bound runtime so it completes), and verify a green full `nightly.yml` run.
5. **Documentation & claims truthfulness:**
   - Update `README.md`, `docs/positioning.md`, `docs/postgresql-compatibility.md`,
     `docs/user-guide.md`, `docs/testing.md`, and `docs/architecture.md`:
     - Label PCI 87.1% clearly as a self-assessment rubric; list unsupported everyday PostgreSQL
       syntax (`JOIN ... USING`, `UPDATE ... FROM`, `DELETE ... USING`, PK updates, `INTERVAL`,
       `ROLLUP`, `LATERAL (SELECT ...)`, writable CTEs, `ALTER COLUMN`, expression/partial indexes,
       `PREPARE`/`EXECUTE`, dollar quoting, etc.).
     - Remove or transparently qualify the non-apples-to-apples Docker PG16 comparison and
       rule-based NDCG@10 claim in `docs/positioning.md`.
     - Fix broken documented examples (`USING BITMAP (specs)`, `COMPACT TABLE <name>`, `LATERAL`
       SRF claim, stale file counts in `docs/testing.md`, `docs/architecture.md` physical type for
       `Uuid`/`Array`, and document the 15-minute RW transaction age limit and UTC-only `TimeZone`).
     - Update `docs/development-process.md` to require server-level (`pgwire`) verification for
       SQL-visible exit criteria and periodic blind audits for milestones adding major SQL/txn
       surface.

When this closes: all four upgraded verification suites run in CI, `nightly.yml` is green,
`fuzz-weekly.yml` has verified execution, and every user-facing doc claim matches measured
evidence.

## Outcome

Delivered in commits `7b8a562`, `52f535f`, and `b683dd9` (push `CI` `51169977283` green, `Deploy demo` `51171125936` green, `Scripts` `51162567352` green):

1. **`SimVfs` crash modes & live-engine crash snapshots:**
   - Added `CrashMode::{Kill9, PowerLossDropUnsynced, PowerLossTornPrefix, PowerLossSparseSectors}` and `SimVfs::crash_with(seed, mode)` (`crates/rizzdb-log/src/sim.rs`), plus `#[cfg(feature = "testing")] Engine::abort_without_shutdown()` (`crates/rizzdb-txn/src/lib.rs`).
   - Updated all 3 live-engine crash snapshot sites (`stateful_sequence.rs`, `metamorphic_harness/mod.rs`, `shuttle_tests.rs`) to abort without clean shutdown and rotate across `CrashMode`s.
2. **Whole-engine simulator (`crates/rizzdb-bench/src/sim.rs`) + TigerBeetle coverage marks:**
   - Added `sim_children` FK table + `sim_ddl_scratch` and 6 new `SimOp` variants (`FkChildOp`, `ChunkedDirtyMemtable`, `DdlInterleavedChunked`, `ConcurrentBackupChunked`, `TriggerIntraL0`, `Kill9OrphanChunkRestart`), plus deterministic end-of-sweep coverage-mark enforcement (`intra_l0_with_chunked > 0`, `orphan_chunk_txn_id_reused > 0`, `backup_concurrent_with_chunked > 0`).
   - Updated `crates/rizzdb-txn/tests/diff/lsm_campaign.rs` (`an_intra_l0_merge_crashed_at_every_operation`) for ADR-0081 direct L0 publish on 600-row inserts.
3. **Server-level `pgwire` Vortex oracle, `verify-blackbox.py`, and `real-fs-crash.py`:**
   - Added `crates/rizzdb-server/tests/suite/pgwire_vortex.rs` verifying strict PG v3.0 wire framing under TCP backpressure + `CancelRequest`, `COPY TO STDOUT` mid-stream `22012`, invalid UTF-8 `22021`, unknown tags, and a seeded 3-session `BEGIN`/`SAVEPOINT`/`COPY`/DML/`25P02`/lock-retry state machine against a reference model.
   - Added `verify-readonly` (`chmod -R a-w` byte- & mtime-identical check) and `verify-corruption-matrix` (manifest/WAL/`.run`/`.seg`/`.blb`) to `scripts/verify-blackbox.py`; added FK child table, multi-row `.blb` commits, interleaved DDL, and periodic `BACKUP TO` + offline `verify` to `scripts/real-fs-crash.py`.
4. **Live PG19 differential, `type-oracle`, `pg_isolation`, `hermitage_elle`, and CI workflows:**
   - Split `norm_val` into distinct `INT`/`DEC`/`FLT`, added `RowDescription` wire OID comparison against PG 19 (resolving PG domain OIDs via `pg_type`), added the `negative-diff` suite (non-literal/`$1` coercion, set-op/`VALUES`/`INSERT` arity, DDL dependency graphs, alias-keyword traps), and fixed two real SQL wire-OID mismatches caught by the new check (`COALESCE`/`GREATEST`/`LEAST`/`UNION` all-`NULL` -> `TEXT` OID `25`, and `NULLIF(NULL, typed)` -> typed operand OID in `crates/rizzdb-sql/src/{ir.rs,coercion.rs}`).
   - Added 2 new `tests/pg_isolation/` specs (`retry-savepoint-copy-delete.spec`, `lock-upgrade-cancel.spec`; total 10 specs) with enforced `# @expect` on `# @pg_compare`, and added `DELETE` + re-insert and `COPY FROM STDIN` paths to `scripts/hermitage_elle.py`.
   - Upgraded `.github/workflows/nightly.yml` (`--features type-oracle` server artifact + fixed & `GITHUB_RUN_NUMBER`-rotating seeds), pinned `actions/cache` SHA and fixed `--target x86_64-unknown-linux-gnu` for `cargo fuzz coverage` in `.github/workflows/fuzz-weekly.yml`, and removed `|| true` with per-crate test targets & regex filters in `.github/workflows/test-strength-weekly.yml`.
5. **Documentation truthfulness:**
   - Updated `README.md`, `docs/positioning.md`, `docs/postgresql-compatibility.md`, `docs/user-guide.md`, `docs/testing.md`, `docs/architecture.md`, `docs/development-process.md`, `docs/experiments/pg-extensions-eval.md`, and `docs/roadmap.md` to align every documented syntax example, physical type mapping (`Uuid -> I128`, `Array -> Text`), file count (`42` `pg_regress`, `10` `pg_isolation`), PCI self-assessment label, Docker comparison and synthetic 10-query NDCG@10 caveats, UTC-only `TimeZone`, 15-minute RW transaction age limit, and server-level `pgwire` verification requirement.
6. **Hosted verification runs:**
   - `fuzz-weekly.yml` run `51162606477` (`52f535f`, 30 s/target): **12/12 targets green** (including `cargo fuzz cmin` and `cargo fuzz coverage` + `llvm-cov`).
   - `nightly.yml` run `51170002141` (`b683dd9`): **16/16 Linux jobs green** (`build-artifacts`, `full` incl. Loom + Shuttle, `differentials`, `sim`, `ltm-oracle`, `fuzz-smoke`, `sanitizers-asan`, `sanitizers-tsan`, `miri`, `storage-column`, `lsm-tiny`, `blackbox`, `real-fs-crash`, `pg-compat`, `orm-compat`, `pg-drivers`); `macos-smoke` was cancelled by GitHub Actions runner-acquisition shortage after 15 m on both attempt 1 and rerun (`macos-smoke` passed in 1 m 27 s on parent commit `52f535f`, run `51162601407`, with identical OS/socket/VFS code).

