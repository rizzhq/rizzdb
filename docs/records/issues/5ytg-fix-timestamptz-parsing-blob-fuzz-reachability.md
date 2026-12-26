---
id: IS-5ytg
title: "Fix Timestamptz parsing, blob fuzz reachability, GucStack commit savepoints, COPY qualification, and array metering"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-5ytg — Fix Timestamptz parsing, blob fuzz reachability, GucStack commit savepoints, COPY qualification, and array metering

## Goal

Close every P1 finding surfaced by the blind BARS re-audit across `core`, `log`, `query`,
`server-ops`, and `wire-copy`:

1. **`core`:** Fix `DataType::Timestamptz.parse_assignment_value` (`crates/rizzdb-core/src/types.rs`)
   to return `Value::Timestamptz` (instead of `Value::Timestamp`) and assert `dt.admits(&val)` in
   `fuzz_core_parsers`.
2. **`log`:** Fix `fuzz_blob_bytes` (`crates/rizzdb-txn/src/testing/fuzz.rs`) so
   `read_blob_metered` receives valid header-derived `payload_len` (and exercises `BlobKind::Array`)
   and reaches chunk/value decoding.
3. **`query`:** Fix `SessionGucs::at_eoxact` (`crates/rizzdb-query/src/session.rs`) to unwind all
   savepoint nesting levels `>= target_level` on `COMMIT` so unreleased savepoints never leak
   `SET LOCAL` or panic on `debug_assert_eq!`.
4. **`wire-copy`:** Qualify `COPY <table> TO STDOUT` via `split_schema_name` +
   `quote_qualified_ident` in `crates/rizzdb-server/src/copy.rs` so `COPY public.t TO STDOUT` is
   immune to `search_path` shadowing.
5. **`server-ops` + `wire-copy`:** Replace hand-rolled `estimate_value_bytes` (`copy.rs`) and
   `estimate_row_bytes` / `fts_search` (`crates/rizzdb/src/lib.rs`) with `Value::heap_bytes()` /
   `query_memory::value_bytes` so `Value::Array` cannot bypass `MAX_PORTAL_PARAMS_BYTES_PER_CONN`
   or `QueryMemoryPool`.

## References

- `refs/postgres/src/backend/utils/misc/guc.c` (`AtEOXact_GUC`), `refs/postgres/src/backend/utils/adt/ruleutils.c`.

## Outcome

Closed all five P1 findings surfaced by the blind BARS re-audit across `core`, `log`, `query`,
`server-ops`, and `wire-copy`:

1. **`core` (`crates/rizzdb-core/src/types.rs`):** Fixed `DataType::Timestamptz.parse_assignment_value`
   to return `Value::Timestamptz` (instead of `Value::Timestamp`), unblocking `TIMESTAMPTZ[]` text
   parsing and `CAST(... AS TIMESTAMPTZ)`, and added `dt.admits(&val)` assertions across
   `parse_assignment_value` types in `fuzz_core_parsers`.
2. **`log` (`crates/rizzdb-txn/src/testing/fuzz.rs`):** Updated `fuzz_blob_bytes` to derive
   `BlobRef.len`/`crc` from the blob record header at `HEADER_LEN` and exercise `BlobKind::Array`
   so fuzz inputs reach chunk/value decoding and `TrackedBuf` metering.
3. **`query` (`crates/rizzdb-query/src/session.rs`):** Fixed `SessionGucs::at_eoxact` to unwind
   savepoint nesting levels `target_level..=self.nest_level` in reverse on `COMMIT`, eliminating
   `SET LOCAL` leaks and `GucStack` corruption when committing with unreleased savepoints.
4. **`wire-copy` (`crates/rizzdb-server/src/copy.rs`):** Schema-qualified `COPY <table> TO STDOUT`
   via `split_schema_name` + `quote_qualified_ident` so `COPY public.t TO STDOUT` is immune to
   `search_path` shadowing and empty `search_path`.
5. **`server-ops` + `wire-copy` (`copy.rs`, `crates/rizzdb/src/lib.rs`):** Replaced hand-rolled
   `estimate_value_bytes` / `estimate_row_bytes` / `fts_search` value matches with
   `Value::heap_bytes()`, closing the `Value::Array` metering bypass on `Bind` portals, `COPY`,
   `insert_rows`, and `fts_search`.
6. **Verification:** Permanent regression tests added in `session.rs` and `pgwire_basic.rs`;
   `cargo xtask check-disallowed`, `cargo xtask health --check`, and `scripts/check-closeout.py
   --pre-push` pass cleanly.
