---
id: ISS-svf9
title: "Harden pgwire binary array/NUMERIC codecs, UTF-8 parsers, float overflow, and Extended Query DDL validation"
status: done
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
closed: 2026-12-23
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

## Outcome

- **Binary array OOM/CPU-spin hardening (`crates/rizzdb-core/src/array.rs`):** `decode_pg_binary_array`
  rejects `d <= 0` dimensions when `ndim > 0` and checks `total.checked_mul(4) <= remaining`
  before `Vec::with_capacity(total)`, preventing 20–28 B payloads from triggering OOM aborts or
  `format_dim_rec` spins.
- **UTF-8-safe parsers (`crates/rizzdb-core/src/types.rs`, `crates/rizzdb-server/src/protocol.rs`):**
  Replaced byte-index `&str` slicing in `parse_uuid_bytes`, `split_tz_suffix`, and
  `parse_deallocate_command` with ASCII byte-slice prefix/suffix validation so multi-byte UTF-8
  inputs never panic.
- **Lossless binary `NUMERIC[]` wire encoding (`crates/rizzdb-core/src/types.rs`, `array.rs`,
  `crates/rizzdb-server/src/wire.rs`):** Added `DataType::parse_array_element` (using
  `Decimal::parse_untyped` at the canonical `ADR-0026` dispatch point) across array canonicalization,
  validation, unnest, subscript, and binary encoding, and propagated `Result<bool>` from
  `DataType::write_pg_binary_value` into `write_data_row` so binary `DataRow` cells never silently
  fall back to raw UTF-8 text on encode errors.
- **Strict text float overflow (`crates/rizzdb-core/src/types.rs`):** `DataType::parse_value`
  delegates `Float32`/`Float64` parsing to `parse_pg_float32` / `parse_pg_float`, rejecting
  overflowing finite literals (`1e400`, `1e40`) in Extended `Bind` with `Error::NumericOverflow`
  (`22003`) while preserving explicit `Infinity` / `-Infinity` / `NaN`.
- **Extended Query DDL schema desync (`crates/rizzdb-server/src/protocol.rs`):** Recorded
  `result_shape` on `Describe(S)` even under `staged_ddl == true` and copied `StoredStatement`'s
  `result_shape` into `StoredPortal.described` during `handle_bind` so post-DDL `Bind`/`Execute`
  rejects shape drift with SQLSTATE `0A000` even without `Describe(P)` or after staged-DDL
  rollback.
- **Verification:** Added core unit tests (`array::tests::*`), end-to-end TCP Extended Query tests
  (`pgwire_extended::pgwire_hostile_binary_array_utf8_numeric_float_and_ddl_desync`), committed
  `fuzz/corpus/pgwire_protocol/pgwire_hostile_codecs`, and added live PostgreSQL 19 regression
  queries in `tests/pg_regress/{arrays,uuid_timestamptz}.sql`. Verified with full
  `scripts/check-closeout.py --pre-push` and live PG 19 `pg-regress` + `pgwire` suites (0 failures).

