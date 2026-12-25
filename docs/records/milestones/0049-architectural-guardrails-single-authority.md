---
id: MS-0049
title: "Architectural guardrails, single-authority invariants, and readiness recovery"
status: active
created: 2026-12-25
---

# MS-0049 — Architectural guardrails, single-authority invariants, and readiness recovery

## Goal

Close every systemic root cause surfaced by the independent blind BARS baseline review
([`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md)) so these defect classes
cannot recur, and restore every core subsystem in
[Production Readiness Rubric](../../project/readiness-rubric.md) to `Readiness >= 7.0` before
activating feature milestones (`MS-0048`, `MS-0010`, `MS-0043`):

1. **By-construction tooling guardrails (`tools/xtask`):** close the gaps in `ADR-0113` static
   checks (`MemoryManager::new` outside init, non-constant `with_capacity` in data-path crates,
   `direct_vfs_handles` and `// mem-bounded:` baseline ratchets) and add direct `core` parser
   fuzzing + `MemoryManager` Loom coverage (`IS-dk7q`).
2. **Exhaustive spill & window bounds:** fix the P0 spilled `LAG` OOM/overflow, meter
   `MonotonicDeque`, enforce a compile-time exhaustive `WindowFunc` spill oracle, and gate
   `PreAggJoin` on soft reservation with spillable fallback (`IS-eeb7`).
3. **Single-authority `.seg` framing & metered Roaring decode:** delete the 3× copy-pasted `.seg`
   reader/writer/footer/`Candidates` codepaths in `rizzdb-index` (eliminating the FTS `rb.max()`
   divergence and preparing `index-fmt` ahead of `MS-0043`), delete the unmetered Roaring decode
   twin, wire `Resources` into `json_bitmap`, and patch inner posting CRCs in `fts_decoder`
   (`IS-hd59`).
4. **End-to-end `MemoryManager` & `FilePool` plumbing:** route parallel FTS base builds, online
   `verify`, staged `CREATE UNIQUE INDEX`, `txn/spill.rs`, and `VfsBlobReader` through engine
   budgets and pooled FDs (`IS-4y0p`).
5. **Single-authority SQL quoting, GUC/control parsing, & bounded binder/wire surfaces:** centralize
   SQL quoting (`rizzdb-sql`) and GUC/control/maintenance gates (`rizzdb-query`), cap `SqlBinder`
   view-DAG expansions with `Resources` cancellation, chunk `insert_rows_with_durability`, meter
   `COPY TO STDOUT`, and add `COPY`/X.509 DER/view fuzz seeds (`IS-2y3b`).

## Exit criteria

1. **Zero open P0/P1 findings from the 2026-12-25 BARS baseline:** all five `MS-0049` issues
   (`IS-eeb7`, `IS-dk7q`, `IS-hd59`, `IS-4y0p`, `IS-2y3b`) are `done` with permanent regression
   tests and oracles covering both `Lsm` and `Column` storage (and `pgwire` for SQL/GUC/COPY/
   catalog/control-command behavior).
2. **By-construction static & health ratchets active on push CI:** `cargo xtask check-disallowed`
   enforces the `MemoryManager::new` init-only ban and data-path non-constant `with_capacity` rule;
   `cargo xtask health --check` ratchets `direct_vfs_handles` and `// mem-bounded:` counts against
   `docs/project/health-baseline.json`, and `index-fmt` intra-subsystem DRY duplication drops from
   the `26.3%` baseline by at least 5 percentage points after `.seg` framing consolidation.
3. **Exhaustive spill, memory-budget, and fuzz/concurrency oracles pass:**
   - `spill_oracle_harness` exhaustively matches every `WindowFunc` variant (compile-time check, no
     `_ =>`) including spilled `LAG`/`LEAD` with `i64::MAX` offset, sliding `MIN`/`MAX`,
     `RANGE`/`GROUPS`, `WITH RECURSIVE ... UNION`, and tight-pool `PreAggJoin`.
   - `fuzz-smoke` exercises `core_parsers`, `fts_decoder` (reaching `decode_candidates` via inner
     CRC patching), `pgwire_protocol` (`COPY` frames + X.509 DER), and `sql_parser` (view-DAG
     seeds) with zero crashes/panics.
   - `MemoryManager` Loom model passes under `--cfg loom` and `COPY TO STDOUT` + FTS base build
     stay bounded under tight `MemoryManager` budgets (`alloc_telemetry` / `StatsAlloc`).
4. **Core readiness restored (`Readiness >= 7.0` everywhere):** a fresh independent blind re-audit
   of the ten `Harden` subsystems (`exec-subq`, `index-fmt`, `sql`, `seg-orch`, `exec-core`,
   `wire-copy`, `txn-core`, `core`, `query`, `server-ops`, plus touched `log` paths) confirms zero
   remaining P0/P1 defects and brings every core subsystem in
   [`docs/project/readiness-rubric.md`](../../project/readiness-rubric.md) to `Readiness >= 7.0`.
5. **Full verification matrix green:** `scripts/check-closeout.py --pre-push`, `scripts/records.py
   check`, and a full hosted [`nightly.yml`](../../../.github/workflows/nightly.yml) run on the
   milestone-closing commit pass without regressions.

## Protocol

- **Static & structural telemetry:** run `cargo xtask check-disallowed`, `cargo xtask health
  --check`, and `cargo xtask health --json` before and after `MS-0049` on the same workspace to
  record exact `before -> after` deltas (`Det-Struct`, `dup_intra`, `direct_vfs_handles`,
  `mem_bounded`).
- **Functional, spill, and `pgwire` verification:** run `scripts/check-closeout.py --pre-push`
  before every push; run `--pre-nightly` and `--differentials` (plus targeted Loom and fuzz-smoke
  targets) on each issue that touches spill, memory accounting, fuzzers, or SQL/server behavior;
  verify SQL quoting, `SET LOCAL`, `VERIFY` `42501`, `COPY TO STDOUT`, and spilled `LAG`/`LEAD`
  over live `rizzdb-server` `pgwire` connections.
- **Independent blind re-audit:** once all 5 issues are merged and green, run fresh read-only
  blind subagents partitioned across the touched subsystems (no access to prior scorecard numbers,
  `docs/records/reviews/`, `docs/records/issues/`, or `git log`), record the report in
  `docs/records/reviews/`, and update [`docs/project/readiness-rubric.md`](../../project/readiness-rubric.md).
- **Closeout gate:** trigger and await a green hosted `gh workflow run nightly.yml` on the
  milestone-closing commit before moving `MS-0049` to `in-review` for user sign-off.

## Scope

In scope: the five systemic prevention & hardening issues above (`IS-eeb7`, `IS-dk7q`, `IS-hd59`,
`IS-4y0p`, `IS-2y3b`) plus a fresh independent blind re-audit at milestone close to re-calibrate
`Readiness` on touched subsystems.

Out of scope: unrelated monolith splits (`parser.rs`, `select.rs`, `ddl.rs`, `copy.rs`) — those
remain tracked as `Prep on touch` for future feature milestones that touch those subsystems.

## References

- `refs/postgres/src/backend/executor/nodeWindowAgg.c` (`tuplestore_alloc_read_pointer`,
  `tuplestore_trim`, `WinGetFuncArgInPartition`): multi-reader streaming window partition cursors
  with out-of-range checks and zero offset-sized in-memory ring preallocation.
- `refs/datafusion/datafusion/execution/src/memory_pool/mod.rs`, `pool.rs`: RAII `MemoryReservation`
  and soft `try_grow` checks enabling operator spill/fallback under tight budgets.
- `refs/tantivy/src/directory/composite_file.rs`, `refs/roaring-rs/roaring/src/bitmap/serialization.rs`:
  single composite segment container/footer framing across index families and exact Roaring
  serialized container invariants.
- `refs/pebble/file_cache.go`, `refs/rocksdb/db/blob/blob_file_cache.cc`: shared FD cache across
  SST and blob readers so blob/spill reads never bypass process open-file limits.
- `refs/postgres/src/backend/utils/misc/guc.c` (`AtEOXact_GUC`, `GUC_ACTION_LOCAL`),
  `refs/postgres/src/backend/utils/adt/ruleutils.c` (`quote_identifier`,
  `quote_qualified_identifier`), `refs/cockroach/pkg/sql/sem/tree/format.go`: single SQL identifier
  quoting authority and transaction-scoped `SET LOCAL` GUC rollback/commit restoration.
