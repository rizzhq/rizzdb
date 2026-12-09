---
id: ISS-0144
title: "Batched OTLP ingest and adaptive WAL sizing for observability workloads"
status: done
priority: P2
milestone: MS-0016
depends: []
created: 2026-12-07
adrs: [ADR-0047, ADR-0018]
closed: 2026-12-09
---

# ISS-0144 — Batched OTLP ingest and adaptive WAL sizing for observability workloads

## Goal

- In Probe D ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), `rizzdb-otel` ingests
  `15.3k–25.8k rec/s` over OTLP/HTTP JSON (`store.rs:247` executes prepared single-row `INSERT`s in
  a loop maintaining 10 secondary indexes synchronously), and small OTel/Events databases retain
  `20–32 MiB` of preallocated WAL even when live data is `<5 MiB` (`rizzdb-events`: `22.7 MiB` vs
  DuckDB `2.0 MiB`).
- When closed: OTLP batch ingest uses direct multi-row engine inserts (avoiding per-row SQL
  prepared-statement dispatch overhead) and optional async/group durability for telemetry streams,
  and small databases size initial WAL segments adaptively instead of immediately preallocating
  tens of MiB.

## Behavior

1. **Direct multi-row transactional insert API (`rizzdb-txn`, `rizzdb`):**
   - Add `Txn::insert_batch(&mut self, t: TableId, rows: impl IntoIterator<Item = Row>) -> Result<usize>`
     in `crates/rizzdb-txn/src/txn/write.rs`, resolving the table definition, table handle, and
     ordered-index descriptors once per batch while preserving every schema check, primary-key
     uniqueness check, unique-index probe, snapshot liveness check, and secondary/bitmap/FTS index
     update performed by `Txn::insert`.
   - Expose `Database::insert_rows(&self, table: &str, rows: I) -> Result<usize>` (`Durability::Sync`)
     and `Database::insert_rows_with_durability(&self, table: &str, rows: I, durability: Durability) -> Result<usize>`
     in `crates/rizzdb/src/lib.rs`, mapping live columns once and executing one atomic transaction
     without per-row SQL AST cloning or `$N` expression binding.
2. **Batched OTLP ingest (`rizzdb-otel`):**
   - Add `pub durability: Durability` to `OtelConfig` (defaulting to `Durability::Async` for
     high-throughput telemetry streams; callers requiring per-batch `fdatasync` can set
     `Durability::Sync`).
   - Route `OtelStore::ingest_traces_json`, `ingest_logs_json`, and `ingest_metrics_json` through
     `Database::insert_rows_with_durability`, sharing repeated `Value::Text` `Arc<str>`s (service
     name, metric name/type/unit, empty strings, empty `"{}"` attributes) across each batch and
     skipping empty attribute-map construction.
3. **Adaptive WAL segment sizing (`rizzdb-log`):**
   - When `WalWriter::create_with(..., segment_size, preallocate = true)` is opened with
     `segment_size > 1 MiB` (`ADAPTIVE_MIN_SEGMENT_SIZE = 1024 * 1024`), start with
     `current_segment_size = 1 MiB` and store `next_segment_size = 1 MiB` in `WalShared`.
   - On each rollover, adopt the rolled-in segment's actual size (`Spare::size` when promoted from
     `SpareMaker`, or the newly created segment's size) as `current_segment_size` and double
     `next_segment_size` up to `segment_size` (`1 → 2 → 4 → 8 → 16 MiB`).
   - A fresh `< 5 MiB` database created with `DatabaseConfig::default()` (`segment_size = 16 MiB`)
     now allocates at most `2 MiB` WAL (`1 MiB` active + `1 MiB` spare) instead of `32 MiB`, while
     sustained writers ramp smoothly to full `segment_size` segments with zero commit-path
     size-growth `sync_data` and full `WalReader` crash-recovery compatibility.

## Tests

- `crates/rizzdb-log/src/wal.rs`: unit tests verifying adaptive segment sizing (`16 MiB` target
  starts at `1 MiB` active + `1 MiB` spare, ramps `1 → 2 → 4 → 8 → 16 MiB` across rollovers,
  survives halt/crash at every operation during adaptive rollovers with spares, and preserves exact
  fixed sizing when `segment_size <= 1 MiB` or `preallocate == false`).
- Durability review (`docs/development-process.md`): fresh `research` subagent review of the
  `crates/rizzdb-log/src/wal.rs` diff plus `rizzdb-log` + `rizzdb-txn` crash/recovery tests.
- `crates/rizzdb/tests/suite/facade_and_server.rs`: unit test verifying `Database::insert_rows` and
  `Database::insert_rows_with_durability` (live-column mapping after `ALTER TABLE DROP COLUMN`,
  duplicate-key atomicity/rollback, secondary index visibility, reopen durability).
- `crates/rizzdb-otel/tests/otel_backend.rs`: verify both `Durability::Async` and `Durability::Sync`
  OTLP ingest + reopen parity.
- Probe D1 (`rizzdb-experiment otel-probe`): verify ingest throughput `>= 2×` over baseline
  (`>= 35k / 45k / 60k rec/s`) and `small_db_wal <= 4 MiB` (down from `32.00 MiB`).

## Outcome

- **Direct multi-row batch insert API (`crates/rizzdb-txn/src/txn/write.rs`, `crates/rizzdb/src/lib.rs`):**
  Added `Txn::insert_batch` (resolving table metadata, authority handle, and index descriptors once
  per batch with single-lookup `own_keys` tracking when no unique secondary index exists) and
  exposed `Database::insert_rows` (`Durability::Sync`) + `Database::insert_rows_with_durability`.
- **Zero-allocation batched FTS commit path (`crates/rizzdb-index/src/fts/mod.rs`, `crates/rizzdb-txn/src/fts.rs`):**
  Added `FtsInsertScratch` + `FtsIndex::insert_doc_with_scratch` reusing `TokenizeScratch` across
  documents (eliminating per-row `Vec<String>` and `HashSet` allocations) and batched lock
  acquisition once per fulltext index per single-table commit in `FtsStore::apply_commit`.
- **Batched OTLP ingest (`crates/rizzdb-otel/src/store.rs`):**
  Added `OtelConfig::durability` (default `Durability::Async`), switched `ingest_{traces,logs,metrics}_json`
  from prepared single-row `INSERT`s to `Database::insert_rows_with_durability`, added a
  single-pass reusable-buffer `format_otlp_attributes_into` serializer, borrowed log bodies via
  `Cow<str>`, and reused shared `Arc<str>` values across each batch.
- **Adaptive WAL preallocation (`crates/rizzdb-log/src/wal.rs`):**
  When `preallocate == true && segment_size > 1 MiB`, `WalWriter` starts at `1 MiB` active + `1 MiB`
  spare and monotonically doubles `next_segment_size` up to `segment_size` on rollover while
  tracking each segment's actual file length (`current_segment_size` / `Spare::size`). Reviewed by
  a fresh `research` durability reviewer (stale-spare monotonicity edge case found and fixed).
- **Probe D1 release verification (`testing: off`, 2 vCPU VM):**
  - `ingest (spans / logs / metrics)`: `15.3k / 20.6k / 25.8k` (audit) → **`53,935 / 47,266 / 80,549 rec/s`** (**3.52× / 2.30× / 3.12×**; target `>= 35k / 45k / 60k`).
  - `small_db_wal` (default `DatabaseConfig` with `16 MiB` target segment): `32.00 MiB` → **`2.00 MiB`** (**16× reduction**, target `<= 4 MiB`).
  - `overview p50`: **`7.065 ms`** (`< 8 ms`, no regression).
- **ADRs amended:** `ADR-0018`, `ADR-0047`.

