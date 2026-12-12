---
id: ISS-dkt4
title: "Fix pgwire binary NUMERIC result encoding and align PostgreSQL SQLSTATE codes"
status: done
priority: P1
milestone: MS-0026
depends: []
created: 2026-12-11
closed: 2026-12-12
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

## Behavior

- **PostgreSQL v3 binary `NUMERIC` wire codec (`crates/rizzdb-core/src/types.rs`):**
  - Implement `Decimal::write_pg_binary(&self, out: &mut Vec<u8>)` and `Decimal::decode_pg_binary(bytes: &[u8]) -> Result<Decimal>` using PostgreSQL's canonical base-10000 wire framing (`ndigits: i16`, `weight: i16`, `sign: u16` (`0x0000` positive/zero, `0x4000` negative), `dscale: u16`, `digits: [i16; ndigits]`).
  - Split integer and fractional base-10000 groups without overflowing `u128` across the full 1..=38 digit precision and 0..=38 scale range (including `0`, `0.00`, negative values, fractional-only `weight < 0` such as `0.00005`, trailing zeros such as `-10000.00`, and 38-digit extrema).
  - Decode rejects truncated payloads, negative `ndigits`, non-finite/unknown sign flags (`NaN`, `±Infinity`), out-of-range digits (`>= 10000`), non-zero digits past `dscale`, and values exceeding 38 decimal digits (`Error::NumericOverflow` or `Error::InvalidValue`).
  - Update `Value::pg_binary` and `Value::write_pg_binary` to emit PostgreSQL binary `NUMERIC` bytes, add OID `1700` to `DataType::decode_pg_binary_oid` and `Self::Decimal` to `DataType::decode_pg_binary`, and return `true` from `DataType::pg_supports_binary()` for all types (eliminating the mixed text/binary format mismatch in multi-column `binary=True` queries).
- **PostgreSQL `SQLSTATE` alignment (`crates/rizzdb-core/src/error.rs`, `types.rs`, `vec_expr.rs`, `expr_eval.rs`, `subquery.rs`, `crates/rizzdb-server/src/wire.rs`):**
  - Add `Error::DivisionByZero` (mapped to `SQLSTATE 22012`) and use it for integer, float, and decimal `/` and `%` division by zero across `types.rs` and `vec_expr.rs`.
  - Use `Error::NumericOverflow` (`22003`) consistently for integer arithmetic and unary negation overflow in `vec_expr.rs` and `expr_eval.rs`.
  - Use `Error::CardinalityViolation` (`21000`) when a scalar subquery returns more than one row (`subquery.rs`).
  - Verify `sqlstate()` covers `22012`, `22003`, `2201B`, `21000`, `22023`, `22P02`, `23502`, `23503`, `23505`, `23514`, `40001`, `25P01`, `3B001`, `42P01`, `42703`, `42P07`, `42601`, `42501`, `53200`, `57014`, `0A000`.

## Tests

- Unit tests in `crates/rizzdb-core/src/types.rs` verifying exact PostgreSQL binary `NUMERIC` wire byte layouts (against known PG 16 wire encodings) and round-trip encode/decode across `0`, `0.00`, `12345.67`, `-10000.00`, `0.00005`, `-0.00000001`, 38-digit max/min integers, 38-digit fractions, and malformed/overflow/NaN rejection.
- Server integration tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs` verifying:
  - Single-column and multi-column binary (`format=1`) `NUMERIC` parameter binding and result decoding (including narrow & 38-digit decimals alongside `BIGINT`, `TEXT`, `BOOL`, `FLOAT8`, `DATE`, `TIMESTAMP`, `BYTEA`, `JSON`, `NULL`).
  - Exact `SQLSTATE` codes over `pgwire`: `22012` (`SELECT 1 / 0`, `1.0 / 0.0`, `1.5 / 0.0`), `22003` (overflow), `2201B` (invalid regex), `21000` (scalar subquery >1 row & `ON CONFLICT` duplicate), `22023` (`NUMERIC(39, 0)`), `22P02` (invalid literal).
- Live `psycopg` v3 `binary=True` verification against `rizzdb-server` and PostgreSQL 16.

## Outcome

- Implemented PostgreSQL v3 binary `NUMERIC` wire encoding and decoding ([`Decimal::write_pg_binary`](crates/rizzdb-core/src/types.rs) and [`Decimal::decode_pg_binary`](crates/rizzdb-core/src/types.rs)) using canonical base-10000 big-endian framing across the full 1..=38 digit precision and 0..=38 scale range, wired into `Value::pg_binary`, `Value::write_pg_binary`, `DataType::decode_pg_binary_oid(1700)`, and `DataType::decode_pg_binary`, and enabled `DataType::pg_supports_binary() -> true` for all types.
- Added [`Error::DivisionByZero`](crates/rizzdb-core/src/error.rs) (mapped to `SQLSTATE 22012` in [`sqlstate`](crates/rizzdb-server/src/wire.rs)), aligned division/modulo by zero (`22012`), integer/negation overflow (`22003`), and scalar-subquery >1-row cardinality errors (`21000`) across `types.rs`, `vec_expr.rs`, `expr_eval.rs`, and `subquery.rs`.
- Added golden byte-level and 38-digit round-trip unit tests in `crates/rizzdb-core/src/types.rs` and multi-column binary `NUMERIC` + `SQLSTATE` integration tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs`.
- Verified with `scripts/check-closeout.py --fast` (1,451 / 1,451 CI nextest tests, clippy, rustdoc, doctests, `xtask`, `--no-default-features`) and a live `psycopg` v3 `binary=True` 12-column round-trip comparing `rizzdb-server` directly against PostgreSQL 16 (exact match).


