---
id: ISS-dkt4
title: "Fix pgwire binary NUMERIC result encoding and align PostgreSQL SQLSTATE codes"
status: planned
priority: P1
milestone: MS-0026
depends: []
created: 2026-12-11
---

# ISS-dkt4 — Fix pgwire binary NUMERIC result encoding and align PostgreSQL SQLSTATE codes

## Goal

Wire-protocol testing with `psycopg` v3 against live PostgreSQL 16 uncovered two `rizzdb-server`
protocol defects:

1. **Multi-column binary queries containing `NUMERIC` fail with client `DataError`:**
   - `SELECT id, d FROM t WHERE id = $1` executed with `binary=True` (`Bind` result format code
     `[1]`) fails in `psycopg` with `DataError: bad value for numeric sign: 0x352E` (`0x352E` is
     ASCII `"5."`, bytes 4..6 of the text string `"12345.67"`).
   - Root cause: `effective_result_format` in `crates/rizzdb-server/src/wire.rs` silently falls
     back to format `0` (text) for `DataType::Decimal` because `DataType::pg_supports_binary()`
     returns `false`, while encoding `id` (`Int64`) in binary (`1`). Clients using `libpq`
     `PQexecParams(..., resultFormat=1)` / `psycopg` binary cursors expect PostgreSQL binary
     `numeric` wire framing (`ndigits`, `weight`, `sign`, `dscale`, base-10000 `i16` digits) when
     binary result format is requested.
2. **Mismatched `SQLSTATE` error codes:**
   - `SELECT 1 / 0` returns `42601` (`syntax_error`) instead of PostgreSQL `22012`
     (`division_by_zero`).
   - Invalid `NUMERIC(25, 5)` precision returns `XX000` (`internal_error`) instead of `22023`
     (`invalid_parameter_value`).
   - Audit `sqlstate()` in `crates/rizzdb-server/src/wire.rs` against PostgreSQL error classes so
     client retry/error-handling logic sees standard codes for arithmetic (`22012`, `22003` numeric
     overflow), invalid regex (`2201B`), `ON CONFLICT` cardinality (`21000`), invalid parameter /
     type syntax (`22P02`, `22023`), constraint violations (`23502`/`23503`/`23505`/`23514`),
     serialization conflict (`40001`), and aborted transactions (`25P02`).

When this issue closes:

- `rizzdb-server` implements PostgreSQL binary wire encoding (and binary parameter decoding) for
  `DataType::Decimal`, and verifies every supported SQL type (`BIGINT`, `DOUBLE PRECISION`,
  `NUMERIC`, `BOOLEAN`, `TEXT`, `BYTEA`, `DATE`, `TIMESTAMP`, `JSON`, `NULL`) in both single-column
  and multi-column `binary=True` round-trips with `psycopg` v3.
- `sqlstate()` returns standard PostgreSQL `SQLSTATE` codes for division by zero, numeric
  overflow, invalid regex, `ON CONFLICT` cardinality violation, invalid type/parameter values, and
  existing constraint/catalog/transaction errors, verified against PostgreSQL 16.
