---
id: ISS-vjtv
title: "DESCRIBE and RETURNING describe read output types from the bound plan"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-1mda]
created: 2026-12-14
adrs: [ADR-0068]
closed: 2026-12-14
---

# ISS-vjtv — DESCRIBE and RETURNING describe read output types from the bound plan

## Goal

`describe.rs` (1,179 LOC) re-derives output column names and types for prepared statements,
`RETURNING`, and wildcards with its own scope and type rules, so `DESCRIBE`/pgwire
`RowDescription` can disagree with what execution returns (the `NATURAL JOIN` and
`RETURNING *` cases in `ISS-4dv9` are instances).

When this issue closes, statement description (prepared `Describe`, `RETURNING`, wildcard
expansion, parameter types) reads names and types from the bound plan produced by `SqlBinder` +
`TypeCoercer`, as DuckDB does from `BoundStatement::types`; `describe.rs` keeps only the
non-query statements it must handle itself, and a property test asserts that described types
equal executed result types over the SQL logic test corpora.

## Behavior

- `PreparedSql::describe` for a query returns the bound plan's output schema: the names and
  types execution returns, aggregates named `count(*)` / `sum(val)` as executed.
- Parameter types come from binding (`ir.rs`), including `LIMIT $n` / `OFFSET $n` (`Int64`),
  `MATCH (...) AGAINST ($n)` and text functions (`Text`), and boolean contexts (`Bool`).
- `RETURNING` items and DML expressions bind in the target table's `BindScope`.

## Tests

- `rizzdb-query` `sqllogictest_corpus_passes_on_every_storage`: every corpus query's description
  equals its executed names and types, on every storage.
- `rizzdb-query` `sql::scope_table::returning_is_described_as_it_executes`: `RETURNING *`,
  `t.*`, expressions, casts and `NULL` items.
- Existing describe tests (`sql::fts`, `sql::ddl_dml` ORM dialect, pgwire) keep their parameter
  types.

## Outcome

- `describe.rs` went from 1,147 to 716 lines: `describe_select_opt`,
  `describe_table_ref`, the CTE schema threading, `describe_select_untyped_nulls` (no callers),
  and the `infer_expr_params` / `infer_expr_type` walker are deleted. The parameter-type rules
  the walker had and the binder lacked moved into `ir.rs` (`param_as`, `infer_func_params`).
- Before the switch the corpus showed 14 description/execution mismatches, all aggregate names;
  now there are none and the runner asserts it.
- Scope cut: execution rejects subqueries in `RETURNING` while description accepts them (a
  statement that fails at execution still describes). The rule stays in `dml.rs`'s validator;
  `infer_expr_type_in_meta` remains for the expression evaluator until ISS-gkw3.
- ADR-0068 amended.

