---
id: MS-0042
title: "Structural hardening: chunked commits, session/lock architecture, type integrity, and server-level oracles"
status: active
created: 2026-12-22
---

# MS-0042 — Structural hardening: chunked commits, session/lock architecture, type integrity, and server-level oracles

## Goal

Consolidate the four architectural weak points exposed by the [2026-12-21 independent review](../reviews/2026-12-21-claude.md)
and its follow-up sibling-class codebase audit, using proven designs from reference databases in
`refs/` (`rocksdb`, `postgres`, `duckdb`, `datafusion`, `mysql`, `tigerbeetle`, `pgwire`,
`sqlparser-rs`), and upgrade our verification stack so entire defect classes are caught
automatically on the server (`pgwire`) path:

1. **Chunked commit, L0 boundary, WAL retention, and backup ([ADR-0081](../adr/0081-large-transactions-are-wal-chunks-with-a-commit.md)):**
   True ADR-0081 direct sorted L0 run publish/recovery (`ISS-0yxa`), unified commit validation and
   symmetric FK conflict recording across normal, chunked, and DDL commits (`ISS-p1va`), and
   chunk-aware WAL retention & verified online backups (`ISS-4vcv`), plus savepoint-compatible
   spilling removing the 16 MiB `pgwire` DML cap.
2. **Lock table and unified SQL session ([ADR-0082](../adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)):**
   Intent locking (`IS`/`IX`), upgrade-safe wait queues, on-demand deadlock DFS (zero persistent
   `WaitGraph`), and whole-state `Txn` reset (`ISS-20c3`); unified `SqlSession` extracted from
   `rizzdb-server/src/protocol.rs` into `rizzdb-query` (`ISS-9h31`).
3. **Type integrity, planner coercion, catalog dependencies, and parser grammar:**
   `Value::Uuid([u8; 16])`, 3-tier `CoercionContext`, non-rounding `Decimal` predicate parameters,
   honest UTC-only `SET timezone` (`0A000`; full IANA support tracked in `ISS-n7qq`), and
   DataFusion/DuckDB-style cast/cross-width unwrapping across all planner access paths (`ISS-3h51`);
   `pg_depend`-style catalog dependency graph, bind-time arity enforcement, and PG/`sqlparser-rs`
   alias keyword sets (`ISS-j2xw`).
4. **Server wire framing, read-only `verify`, release safety, and server-level oracles:**
   Atomic pgwire framing, backpressure cancel safety, strict UTF-8, shared SQL statement splitter,
   and server hardening (`ISS-0n4r`); read-only offline `verify`, exact index verification,
   `[profile.release] overflow-checks = true` (A/B measured), and panic surface reduction
   (`ISS-0qh3`); `SimVfs` kill-crash mode, fixed crash tests, server-level stateful pgwire oracle,
   PG19 negative/DDL/type-oracle differential, green `nightly.yml`, and truthful documentation/claims
   (`ISS-1vsk`).

## Exit criteria

1. All 10 milestone issues (`ISS-0yxa`, `ISS-p1va`, `ISS-4vcv`, `ISS-20c3`, `ISS-9h31`, `ISS-3h51`,
   `ISS-j2xw`, `ISS-0n4r`, `ISS-0qh3`, `ISS-1vsk`) are `done`.
2. **Server-measured ADR-0081 & durability parity:** Over `rizzdb-server` (`pgwire`, both `row`
   and `column` storage), a >30 MiB autocommit `COPY` into a table with unflushed commits, a
   >30 MiB `INSERT ... SELECT` and `UPDATE` (exceeding 16 MiB), concurrent chunked `COPY` +
   parent-delete FK checks, and concurrent `BACKUP TO` across WAL segment rollovers all pass,
   survive `SIGKILL`, and open + verify cleanly (reproducers `DUR-copy-midcommit-spill-brick.py`,
   `DUR-backup-chunked-copy.py`, `TXN-fk-chunked-commit-orphans.py`, `TXN-sql-dml-16mib-cap.py`
   all pass).
3. **Concurrency, lock safety, and session invariants:** All ADR-0082 / lock / retry reproducers
   (`TXN-copy-lost-on-lock-retry.py`, `TXN-stale-delete-preimage.py`, `TXN-spurious-deadlock.py`
   with 0 spurious `40P01` at 8 sessions, `TXN-savepoint-retry-panic.py`) pass on `rizzdb-server`;
   new `RowLockTable` Loom and 4-thread Shuttle models pass with zero mutual-exclusion, leak, or
   liveness failures.
4. **SQL type, planner, arity, dependency, and wire invariants:** Reproducers
   `SQL-uuid-array-unvalidated-text.sql`, `LEAD-param-type-pk-scan.py` (index/PK lookup for
   `int2`/`int4`/`int8`/`CAST($1)` and `LookupJoin`), `SQL-setop-arity.sql`,
   `SQL-view-stale-columns.sql`, `SQL-timezone-ignored.py` (clean `0A000` rejection),
   `SRV-cancel-backpressure-desync.py`, and `STO_verify_false_positive.sql` all pass;
   `rizzdb-server verify --data` succeeds on a read-only (`chmod a-w`) directory without mutating
   any file.
5. **Upgraded verification stack & green `nightly.yml`:** All four new/upgraded verification
   pillars (`SimVfs` `CrashMode::Kill9` + live-engine crash snapshots + `sim.rs` coverage marks,
   `RowLockTable` Loom/Shuttle, server-level `pgwire` stateful oracle, Planner Access-Path
   Invariant Oracle, and PG19 negative/DDL/`--features type-oracle` differential with rotating
   seeds) run and pass in a green full `nightly.yml` run on the milestone-closing commit.
6. **Release overflow-checks A/B & performance:** `[profile.release] overflow-checks = true` is
   measured via `scripts/bench-smoke.py` A/B against the pre-`MS-0042` baseline with zero
   unexplained regressions >10% (any measured overhead is reported transparently in `## Outcome`).
7. **Documentation & claims truthfulness:** `README.md`, `docs/positioning.md`,
   `docs/postgresql-compatibility.md`, `docs/user-guide.md`, `docs/testing.md`, and
   `docs/architecture.md` match verified behavior and evidence (no broken documented examples,
   honest PCI/benchmark/fuzzing claims).

## Protocol

- **Functional & review reproducers (criteria 2–4):** Run against a release `rizzdb-server` binary
  (`cargo build --release --bin rizzdb-server`) over `pgwire` (`psql` / `psycopg`) on fresh data
  directories, plus permanent Rust and Python regression suites in `crates/*/tests/` and
  `scripts/`.
- **Verification matrix (criterion 5):** Full hosted `nightly.yml` run on the milestone-closing
  commit (`gh workflow run nightly.yml`), plus local `scripts/check-closeout.py --pre-push`,
  `--differentials`, Loom (`--cfg loom`), and Shuttle (`--cfg shuttle`).
- **Performance A/B (criterion 6):** `scripts/bench-smoke.py` comparing pre-`MS-0042` baseline
  (`5af5b07`) against the milestone-closing release build on the same host (interleaved rounds,
  median per metric; sub-50 µs flags verified by callgrind or dedicated bench host per
  [Development Process](../development-process.md#measurements)).

## Scope

In:
- `rizzdb-log`, `rizzdb-lsm`, `rizzdb-store`, `rizzdb-txn`, `rizzdb-core`, `rizzdb-sql`,
  `rizzdb-exec`, `rizzdb-query`, `rizzdb`, `rizzdb-server`, `rizzdb-bench` (`sim.rs`),
  `Cargo.toml` release profile, verification scripts/workflows, and living user-facing docs.

Out:
- Full IANA session `TimeZone` evaluation (`ISS-n7qq`, deferred to separate backlog issue).
- Multi-core parallel analytical scaling (`MS-0010`), hosted ops/roles/SIGTERM (`MS-0024`),
  replication/PITR (`MS-0025`), and demo-shop public rate-limiting (tracked separately under
  `MS-0024` / demo hardening).
