---
id: MS-0044
title: "Structural robustness: unified spilled overlay, recovery lifecycle, hostile wire, and engine-scoped SQL"
status: done
created: 2026-12-23
activated: 2026-12-23
closed: 2026-12-23
---

# MS-0044 — Structural robustness: unified spilled overlay, recovery lifecycle, hostile wire, and engine-scoped SQL

## Goal

Eliminate all six structural defect classes surfaced by the post-`MS-0042` 4-domain blind Red-Team
audit (7 P0 + 16 P1 findings) at their root causes — guided directly by reference designs in
`refs/` (`pebble`, `foundationdb`, `cockroach`, `sqlancer`, `postgres`, `rocksdb`, `duckdb`,
`datafusion`) — and install a class-level automatic oracle, metamorphic suite, or fuzz target for
every class so none of them can regress silently:

1. **Unified spilled write-set overlay (`ISS-919z`):** Seal `writes` + `spilled` behind a single
   `TxnOverlay` abstraction (FoundationDB `ReadYourWritesTransaction` / Pebble `Reader` +
   `SeqNumBatchBit` pattern) so `BatchStream`, `scan_chunk*`, FK `matching_children`, `facets`, and
   `index/read` cannot compile if they bypass spilled writes; prove equivalence with a Pebble-style
   metamorphic multi-config runner (`write_set_spill_bytes = 256` vs `4 MiB`).
2. **Derived-index recovery, WAL-end coverage, blob rollover, file retirement, `verify`, and lock
   order (`ISS-9s41`):** Delay `end_replay`/`gc.prune` until after Step 5b (Postgres
   `GlobalVisState` / Pebble `open.go`), include `manifest.index_segments` in WAL-end checks
   (Postgres `minRecoveryPoint`), record 64 MiB blob rollover `finish()` failures in `torn_errors`,
   retire `.seg` files via `retire_queue` instead of direct `vfs.remove` (RocksDB
   `files_to_quarantine` / Pebble `zombie`→`obsolete`), pin `MANIFEST-<n>` and schema format in
   `verify` (Pebble `readState`/`checkpoint` + RocksDB `SuperVersion`), fix `BULK_GATE`/`MAINTENANCE`
   lock-rank inversion and `finish_staged_jbm_build` shutdown deadlock, and add FoundationDB-style
   deterministic `BUGGIFY` / `CODE_PROBE` hooks under `#[cfg(feature = "testing")]`.
3. **Hostile `pgwire` & parser hardening (`ISS-svf9`):** Pre-meter `decode_pg_binary_array`
   (`total * 4 <= remaining`, reject zero dims for `ndim > 0`), lossless binary `NUMERIC[]`
   encoding (CockroachDB `writeBinaryDecimal`), strict float overflow (`22003` vs explicit
   `Infinity`, Postgres `float.c`), byte-slice UTF-8 safe `UUID`/`TIMESTAMPTZ`/`DEALLOCATE`
   parsers, and `Bind`-time Extended Query DDL schema validation (`0A000`, CockroachDB
   `conn_executor_prepare.go` / Postgres `plancache.c` `fixed_result`).
4. **Engine-scoped SQL caches (`ISS-s5zq`):** Eliminate process-global `PlanCache` and
   `write_template::SHAPES` statics in favor of engine/instance-scoped caches with dependency
   digest validation (DuckDB `DatabaseInstance` / CockroachDB `querycache` + `DependencyDigest`).
5. **Transactional DDL, `search_path`, views, and `GENERATED ALWAYS` (`ISS-w9m1`):** Truncate
   `views`, `schemas`, and `sequences` in `ensure_staged_ddl` (DuckDB `CatalogSet`), switch
   `search_path` to schema-first across tables + views (Postgres `namespace.c` / CockroachDB
   `ResolveExisting`), schema-qualify `CREATE VIEW` relations canonically (CockroachDB
   `create_view.go`), and unify `GENERATED ALWAYS` checks across `OVERRIDING USER VALUE SELECT`
   and `ON CONFLICT DO UPDATE` (Postgres `rewriteHandler.c` / CockroachDB `addUpdateCols`).
6. **SQL executor correctness & memory bounds (`ISS-dstd`):** Guard correlated `EXISTS`
   decorrelation against target-list SRFs (Postgres `simplify_EXISTS_query` `hasTargetSRFs` /
   CockroachDB `EliminateExistsProject`), prevent double-evaluation of volatile expressions on
   `Aggregate::fold` overflow/spill (DuckDB `PhysicalHashAggregate`), switch `ARRAY_POSITION` to
   typed equality + checked bounds (Postgres `array_userfuncs.c`), and meter sorted
   `SELECT ... FOR UPDATE` through `QueryMemoryPool` (`Reservation`).

## Exit criteria

1. **Zero open P0/P1 findings across all 6 defect classes:** All 6 milestone issues (`ISS-919z`,
   `ISS-9s41`, `ISS-svf9`, `ISS-s5zq`, `ISS-w9m1`, `ISS-dstd`) are closed with lasting structural
   fixes and accompanying ADRs where contracts/formats/invariants change.
2. **Class-level automated oracles in CI/nightly:** Every one of the 6 defect classes has an
   automated metamorphic, fault-injection, fuzz, or live PostgreSQL 19 differential oracle running
   in `ci.yml` / `nightly.yml` (Pebble-style spilled-vs-unspilled metamorphic oracle, Step 5a/5b
   crash + `CODE_PROBE` coverage checks, hostile binary `ARRAY`/UTF-8 fuzz & pgwire tests,
   multi-`Database` PlanCache isolation test, view `search_path`-invariance + `GENERATED ALWAYS`
   PG19 tests, and NoREC `EXISTS`+SRF / forced-spill `nextval()` / `QueryMemoryPool` tests).
3. **Full verification green:** Local `scripts/check-closeout.py --pre-push` (including live
   PostgreSQL 19 `compat-smoke` with zero skips), `--pre-nightly`, `--differentials`, and hosted
   `nightly.yml` pass 100% of Linux jobs with zero failures.
4. **Focused post-fix blind re-audit clean:** A closing re-audit across all 6 touched areas
   confirms 0 remaining P0/P1 defects in those classes.

## Protocol

- Work through the 6 issues sequentially (`ISS-919z` → `ISS-9s41` → `ISS-svf9` → `ISS-s5zq` →
  `ISS-w9m1` → `ISS-dstd`), committing and pushing each directly to `main`, watching CI in the
  background.
- Gate every code push with `scripts/check-closeout.py --pre-push` (including live PG 19
  `compat-smoke`) and `scripts/check-scripts.py` when scripts change.
- Log any process/tooling/test friction immediately via `scripts/records.py suggest ISS-XXXX "..."`.
- Run `--pre-nightly`, `--differentials`, and hosted `nightly.yml` before moving `MS-0044` to
  `in-review` for user sign-off.

## Outcome

All 10 milestone issues (the 6 planned defect-class issues plus 4 closeout/re-audit follow-ups)
are closed and pushed to `main` (`275bba2`..`7973d82`), accompanied by `ADR-0102` and `ADR-0103`.

### Delivered Issues & ADRs

- `ISS-919z` (`275bba2`, `69c6824`, `ADR-0102`): Unified in-memory and spilled transaction writes
  behind `WriteOverlay` so `BatchStream`, `scan_chunk*`, FK checks, facets, and `index/read` cannot
  bypass spilled writes; added Pebble-style metamorphic spill equivalence oracle (`256 B` vs
  `4 MiB`).
- `ISS-9s41` (`0dd30f2`): Delayed `end_replay`/`gc.prune` until after Step 5b derived-index
  recovery, added `manifest.index_segments` to WAL-end coverage, recorded 64 MiB blob rollover
  `finish()` errors in `torn_errors`, routed `.seg` cleanup through `retire_queue`, pinned
  `MANIFEST-<n>` and schema format in `verify`, separated `STORAGE_MAINT` / `BULK_GATE` /
  `MAINTENANCE` lock ranks, fixed `finish_staged_jbm_build` shutdown deadlock, and installed
  FoundationDB-style `BUGGIFY` / `CODE_PROBE` hooks.
- `ISS-svf9` (`08519bc`): Hardened `decode_pg_binary_array` (`total * 4 <= remaining`, reject
  `d <= 0` for `ndim > 0`), lossless binary `NUMERIC[]` via `DataType::parse_array_element`,
  strict float overflow (`22003`), UTF-8-safe `UUID`/`TIMESTAMPTZ`/`DEALLOCATE` parsers, and
  `Bind`/`Execute` Extended Query DDL shape validation (`0A000`, including staged DDL).
- `ISS-s5zq` (`eac49b6`, `ADR-0103`): Replaced process-global `PlanCache` and
  `write_template::SHAPES` statics with per-`Engine` `EngineSqlCaches` keyed by `engine_id` and
  guarded against multi-schema `search_path` drift.
- `ISS-w9m1` (`b5b9f0d`): Truncated `views`, `schemas`, and `sequences` to `<= base_version` in
  `ensure_staged_ddl`, switched `search_path` lookup to schema-first across tables and views,
  canonically schema-qualified `CREATE VIEW` relations, and enforced `GENERATED ALWAYS` across
  `INSERT ... OVERRIDING USER VALUE SELECT` and `ON CONFLICT DO UPDATE`.
- `ISS-dstd` (`ba3e247`): Guarded correlated `EXISTS`/`IN` decorrelation against target-list SRFs,
  routed volatile `Aggregate::fold` inputs to single-pass execution, switched `ARRAY_POSITION` to
  typed comparison with checked bounds, and metered sorted `SELECT ... FOR UPDATE/SHARE` through
  `QueryMemoryPool` (`Reservation`).
- `ISS-t4he` (`574544f`): Fixed pre-existing `nightly.yml` (`sim` seed `1272`, `lsm-tiny`
  `whole_engine_sim_smoke` seed `6782903344602154874`) online `Engine::verify` WAL replay cutoff so
  already-checkpointed cross-segment chunked commits do not false-positive after WAL cleanup.
- `ISS-mh4r` (`3fc3948`): Remediated all 4 findings from the first blind post-fix re-audit pass
  (rejected nested array element OIDs & element OID mismatches via
  `DataType::resolve_pg_binary_array_elem`, fixed `!txn.live_schemas().is_empty()` single-schema
  cache bypass, enforced schema-first `search_path` in DML `bound.rs` and DDL `ddl.rs`, and
  removed unchecked `WriteOverlay::spilled_has_active` + made `Txn::remove_own_key` fallible).
- `ISS-kcbg` (`b4dfaab`): Remediated the 2 remaining P1 edge cases from the verification re-audit
  pass (schema-first `resolve_copy_relation` in `COPY FROM STDIN`/`COPY TO STDOUT`, and
  pre-mutation `prepare_remove_own_key`/`apply_remove_own_key` for savepoint-less `Txn::delete`
  atomicity).
- `ISS-7rsz` (`7973d82`): Fixed `EngineInner::wait_index_ready` visibility race caught by
  `nightly.yml` `sanitizers-tsan` (`index_extremes_keep_the_first_rows_of_the_order`) by sampling
  `progress.generation()` before `catalog_snapshot()` and waiting for `visible_ts() >= ready_ts`.

### Exit Criteria Verdicts

1. **Zero open P0/P1 findings across all 6 defect classes — MET.**
   All 10 issues in `MS-0044` (`ISS-919z`, `ISS-9s41`, `ISS-svf9`, `ISS-s5zq`, `ISS-w9m1`,
   `ISS-dstd`, `ISS-t4he`, `ISS-mh4r`, `ISS-kcbg`, `ISS-7rsz`) are `done` with lasting structural
   fixes and `ADR-0102` + `ADR-0103`.
2. **Class-level automated oracles in CI/nightly — MET.**
   Every defect class has automated regression/oracle coverage running in `ci.yml` / `nightly.yml`:
   Pebble-style spilled-vs-unspilled metamorphic oracle + spill read-fault atomicity test
   (`chunked_txn.rs`), Step 5a/5b `BUGGIFY`/`CODE_PROBE` + lock-order + cross-segment verify tests
   (`storage_robustness.rs`, `verify_scrub.rs`), hostile binary `ARRAY`/OID/UTF-8/Extended-Query
   DDL tests + fuzz corpus (`array.rs`, `pgwire_extended.rs`, `fuzz/corpus/pgwire_protocol/`),
   multi-engine & single-schema `PlanCache`/`WriteShapeCache` isolation oracle (`ddl_dml.rs`),
   staged-DDL truncation + schema-first `search_path` + `COPY` + `GENERATED ALWAYS` tests
   (`transactional_ddl.rs`, `ddl_dml.rs`, `pgwire_extended.rs`, live PG 19 `schemas.sql` /
   `sequences.sql`), and NoREC `EXISTS`+SRF / forced-spill `nextval()` / `ARRAY_POSITION` /
   `QueryMemoryPool` tests (`spill.rs`, live PG 19 `subselect.sql` / `arrays.sql`).
3. **Full verification green — MET.**
   Verified on final `HEAD` (`7973d82`):
   - Local `scripts/check-closeout.py --pre-push`: 18/18 steps passed (live PostgreSQL 19
     `verify-pg-compat`: `3,897 passed / 0 failed`; ORM/psycopg: `433 passed / 0 failed`).
   - Local `scripts/check-closeout.py --pre-nightly`: 3/3 steps passed (slow tier +
     `rizzdb-query::fast` in `column` and `lsm-tiny`, 222/222).
   - Local `scripts/check-closeout.py --differentials`: 316/316 passed.
   - Hosted push workflows on `7973d82`: `CI` (`51334770213`), `Records` (`51334770243`), and
     `Deploy demo` (`51335882761`) all passed.
   - Hosted `nightly.yml` on `7973d82` (run `51334795410`): **16/16 Linux jobs passed** (`sim`,
     `lsm-tiny`, `storage-column`, `sanitizers-tsan`, `sanitizers-asan`, `differentials`,
     `ltm-oracle`, `miri`, `fuzz-smoke`, `blackbox`, `orm-compat`, `pg-compat`, `pg-drivers`,
     `real-fs-crash`, `build-artifacts`, `full`).
4. **Focused post-fix blind re-audit clean — MET.**
   Independent blind post-fix re-audit across all 6 touched areas initially uncovered 4 P0/P1
   findings (fixed in `ISS-mh4r`, `3fc3948`) and 2 P1 edge cases on verification pass (fixed in
   `ISS-kcbg`, `b4dfaab`), culminating in a clean final verdict of **0 remaining P0/P1 defects**
   across all 6 areas.

## Retrospective

- **What worked well:** Grounding each structural fix in the reference architectures (`refs/pebble`,
  `refs/foundationdb`, `refs/cockroach`, `refs/postgres`, `refs/duckdb`) paid off immediately —
  sealing spilled writes behind `WriteOverlay` (`ADR-0102`) and scoping SQL caches to `Engine`
  (`ADR-0103`) closed whole defect classes structurally instead of patching individual callers.
  Running a true blind post-fix re-audit before sign-off proved its worth twice over, catching a
  real P0 binary-array recursion vector plus 5 subtle P1 edge cases (`ISS-mh4r`, `ISS-kcbg`), and
  gating closeout on 16/16 `nightly.yml` green surfaced two pre-existing bugs (`ISS-t4he` online
  `verify` WAL cutoff and `ISS-7rsz` `wait_index_ready` `visible_ts` visibility race).
- **What caused friction:** Duplicated `search_path` lookup loops across `pg_catalog.rs`,
  `bound.rs`, `ddl.rs`, and `copy.rs` caused shadowing fixes to miss DML/DDL/`COPY` on the first
  pass; nightly-only regimes (`lsm-tiny` sim and TSAN) and the hosted 600s command cap added
  closeout round-trips; and testing-only `agreement::described_if_rows` initially dropped
  `Statement` context. All 5 friction items are recorded in `docs/suggestions.md` for triage
  alongside milestone sign-off.


