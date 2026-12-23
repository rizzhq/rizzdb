---
id: MS-0044
title: "Structural robustness: unified spilled overlay, recovery lifecycle, hostile wire, and engine-scoped SQL"
status: active
created: 2026-12-23
activated: 2026-12-23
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
