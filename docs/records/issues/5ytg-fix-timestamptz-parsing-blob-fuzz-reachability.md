---
id: IS-5ytg
title: "Fix Timestamptz parsing, blob fuzz reachability, GucStack commit savepoints, COPY qualification, and array metering"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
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
