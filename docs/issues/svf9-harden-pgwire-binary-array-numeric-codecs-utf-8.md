---
id: ISS-svf9
title: "Harden pgwire binary array/NUMERIC codecs, UTF-8 parsers, float overflow, and Extended Query DDL validation"
status: planned
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
---

# ISS-svf9 — Harden pgwire binary array/NUMERIC codecs, UTF-8 parsers, float overflow, and Extended Query DDL validation

## Goal

Fix five hostile-input and wire-protocol correctness defects in `rizzdb-core` and `rizzdb-server`,
guided by CockroachDB (`refs/cockroach/pkg/sql/pgwire/pgwirebase/encoding.go`, `types.go`,
`conn_executor_prepare.go`) and PostgreSQL (`arrayfuncs.c`, `numeric.c`, `float.c`, `uuid.c`,
`plancache.c`):

1. **Remote OOM/CPU-spin crash in `decode_pg_binary_array` (P0):** In
   `crates/rizzdb-core/src/array.rs`, validate `total * 4 <= remaining_bytes` (each binary array
   element consumes at least a 4-byte length prefix) before `Vec::with_capacity(total)` and reject
   zero-length dimensions (`d == 0`) when `ndim > 0` so crafted 20–28 B payloads can neither trigger
   `SIGABRT` OOM nor spin `format_dim_rec`.
2. **Multi-byte UTF-8 slicing panics (P1):** Replace byte-index `&str` slicing in `parse_uuid_bytes`,
   `split_tz_suffix` (`crates/rizzdb-core/src/types.rs`), and `parse_deallocate_command`
   (`crates/rizzdb-server/src/protocol.rs`) with byte-slice / UTF-8-safe prefix/suffix checks.
3. **Lossless binary `NUMERIC[]` wire encoding (P1):** Encode `DataType::Decimal` elements inside
   `encode_pg_binary_array` via exact arbitrary-scale `Decimal::parse_untyped` / base-10000 binary
   encoding (never truncating at `scale = 6` and never falling back to raw UTF-8 text inside a
   binary `DataRow` cell on error).
4. **Strict text-format float overflow in Extended `Bind` (P1):** In `DataType::parse_value` /
   `parse_pg_text_param` (`crates/rizzdb-core/src/types.rs`), reject overflowing float text
   (`"1e400"` → `!val.is_finite()` when input is not an explicit `inf`/`infinity` token) with
   `Error::NumericOverflow` (`22003`) instead of silently storing `+Infinity`.
5. **Extended Query DDL schema desync (P1):** Copy `StoredStatement.result_shape` into
   `StoredPortal.described` in `handle_bind` (validating against post-DDL schema at `Bind` time and
   failing with `0A000` when result shape changed) and record `result_shape` even when
   `staged_ddl == true` (`crates/rizzdb-server/src/protocol.rs`).
6. **Fuzz & live PG 19 regression tests:** Expand fuzz coverage (`pgwire_protocol` + binary array /
   hostile UTF-8 seeds) and add `pgwire` / live PostgreSQL 19 tests for all five classes.
