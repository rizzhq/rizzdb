---
id: ISS-yryk
title: "Infer parameter types in COALESCE, GREATEST, NULLIF, UNION, and timestamp/interval, and type ::regclass independent of the value"
status: done
priority: P1
milestone: MS-0034
depends: []
created: 2026-12-14
closed: 2026-12-20
---

# ISS-yryk — Infer parameter types in COALESCE, GREATEST, NULLIF, UNION, and timestamp/interval, and type ::regclass independent of the value

## Goal

Found by the MS-0032 closeout audit ([review](../reviews/2026-12-14-claude.md)) (pgwire domain).

- Unknown parameters get no type from a sibling in `coalesce(a, $1)`, `greatest(id, $1)`,
  `nullif(id, $1)` or across `UNION` branches, so Parse/Describe fails where PostgreSQL infers it.
  Timestamp/interval arithmetic with a parameter has the same gap.
- `x::regclass` is described with one type but returns another depending on the value
  (`ir.rs` vs `funcs.rs`).

Done when these statements describe and execute with the PostgreSQL types (checked against the
reference DB) and each has a test.

## Outcome

Fixed parameter type inference and `::regclass` Describe/Execute type agreement across `rizzdb-sql`:

- **`UNION` branch parameter & untyped-literal inference (`rizzdb-sql/src/ir.rs`):** After binding
  all `UNION` branches, `SqlBinder::bind_select` now resolves the common column type across typed
  branches and propagates it back into bare `$n` parameters, untyped string literals, projection
  metadata, and `output_schema` across every branch (`SELECT 1 UNION ALL SELECT $1`, `SELECT $1
  UNION ALL SELECT b FROM t`, multi-branch `UNION`).
- **Scalar & date/time function parameter inference (`rizzdb-sql/src/ir.rs`):** Updated
  `params_as_common` to prefer typed operands over untyped string literals (`COALESCE('1', $1, id)`
  infers `$1` as `int4`), added `MOD` alongside `COALESCE`/`GREATEST`/`LEAST`/`NULLIF`, and added
  parameter inference for `DATE_TRUNC`, `EXTRACT`, and `DATE_PART` (`$1: text`, `$2: timestamp`)
  as well as `PG_REGCLASS`, `TO_REGCLASS`, `TO_REGNAMESPACE`, and `TO_REGTYPE` (`$1: text`).
- **Static/runtime `::regclass` agreement & two-pass `Describe` (`rizzdb-sql/src/describe.rs`):**
  With `PG_REGCLASS` inferring unspecified `$1` as `text` before result typing, `$1::regclass`
  consistently describes and executes as `int8` (and explicit integer-OID `$1::regclass` describes
  and executes as `text`), never varying by runtime value. `describe_stmt_with_hints` now re-runs
  `describe_typed` whenever pass 1 inferred any new parameter types so earlier occurrences (e.g.
  `SELECT $1 FROM t WHERE id = $1`) describe with their inferred type.
- **Verification:** Added `pgwire_param_inference_union_coalesce_datetime_and_regclass` in
  `crates/rizzdb-server/tests/suite/pgwire_extended.rs` covering `Parse`/`Describe`/`Bind`/`Execute`
  in text and binary formats; verified with `scripts/check-closeout.py --pre-push`.

