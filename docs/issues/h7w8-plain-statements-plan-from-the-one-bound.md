---
id: ISS-h7w8
title: "Plain statements plan from the one bound statement; the logical binder is deleted"
status: done
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0073]
closed: 2026-12-14
---

# ISS-h7w8 — Plain statements plan from the one bound statement; the logical binder is deleted

## Goal

A `SELECT` on the typed path is still bound twice, by two binders with two typing rule sets:
- `SqlBinder` (`rizzdb-sql/src/ir.rs`) with `TypeCoercer` binds it for the typed checks, the
  aggregate plan and the expression operators;
- the logical binder (`rizzdb-sql/src/binder.rs`, 947 lines) binds the plain part again into
  a `LogicalPlan`, with its own strict typing (no implicit casts, ADR-0010/ADR-0026 era).

On top of that, `compile_order_keys` binds the whole statement again, and `compile_expr` binds
each expression item again. ISS-sq0b brought short statements back to the `046e439` figures
by removing copies (ADR-0072) and the pushdown page re-plan, not by binding once. The double
binding costs about 10–15k instructions per short statement (`binder::bind_select` plus
`BindScope::from_table`, which copies every column name twice). It also keeps two places where
a scoping or typing rule can diverge, the pattern MS-0032 exists to remove.

When this issue closes:
- `LogicalPlan` lowers from the coerced `BoundSelect`.
- Order keys and expression items compile from that same bound statement's slots.
- `binder.rs` is deleted.
- Every short statement in the ISS-sq0b set costs no more instructions than it does after
  ISS-sq0b.

## Outcome

Each `SELECT` path binds the statement once with `SqlBinder` + `TypeCoercer` and lowers its plan
from that one result. The logical binder (`rizzdb-sql/src/binder.rs`, 947 lines) is deleted.
ADR-0073 records the decision.

- **Lowering (`rizzdb-sql/src/lower.rs`):**
  - `lower_select` / `plan_select`: plain and aggregate single-table statements.
  - `lower_table_predicate`: one scan conjunct.
  - `lower_aggregate_input`: the input of an `AggregatePlan`.
  - These keep the plain operators' typing rules and error messages, so no test expectation
    changed.
- **Native aggregates (`vec_agg.rs`):** the input plan comes from the aggregate's own bound
  statement through `lower_aggregate_input` and `run_logical`. The synthesized plain
  `SelectStmt` and the second bind are gone.
- **Vectorized scan (`vec_expr.rs`):** binds once. From the bound statement it derives:
  - which conjuncts are pushed (those that lower) and which run after the scan;
  - the scanned columns;
  - the sort/limit pushdown (every key a column, nothing filtered after the scan);
  - the compiled items and post-scan sort keys, remapped from input slots to scanned
    positions.

  This replaces the AST-side pruning, filter split and ORDER BY pushdown heuristics on this path
  and the per-item and whole-statement rebinds. `compile_order_keys` and `CompiledScanItem` are
  gone. The row-interpreter fallback still builds its AST base statement; ISS-4k7w retires it
  together with the `SqlExpr` evaluator.
- **Binder costs:**
  - The scope moves onto the binder's stack instead of being copied.
  - `push_item` / `push_join` take owned column lists.
  - Coercion works in place and reuses node allocations.
  - `BoundSelect.original` is kept only for nested statements, and a new `wildcard` flag
    replaces the one top-level use.
  - The dead `TypedExpr::to_sql_expr` is deleted.
- **Rule fix found by the switch:** an `ORDER BY` name shared by two different outputs is now
  ambiguous in `SqlBinder`, as in PostgreSQL and as the logical binder had it. The same column
  twice stays one key. Regression test:
  `scope_table::order_by_a_name_of_two_outputs_needs_them_equal`.

**Measurements**

Callgrind instructions per statement against post-ISS-sq0b (`f7fb4a9`) on the same host:
median of 3 interleaved runs, each (21 repeats − 1 repeat) / 20. The run-to-run spread of one
binary is up to ±4%.

| Query | post-sq0b | ISS-h7w8 | Δ |
|---|---:|---:|---:|
| `pk_lt_50` | 202,867 | 204,116 | +0.6% (ranges overlap) |
| `lit_scalar` | 227,668 | 217,350 | −4.5% |
| `agg_small` | 157,607 | 140,370 | −10.9% |
| `sql_pk_point` | 448,001 | 451,616 | +0.8% (ranges overlap) |
| `pk_lt_100_null` | 554,862 | 553,139 | −0.3% |
| `scalar_subq` | 9,624,824 | 9,547,884 | −0.8% |
| `union_distinct_cat` | 14,644,452 | 14,634,402 | −0.1% |
| `cte_union` | 3,914,538 | 3,916,830 | +0.1% |
| `max_cat2` | 9,329,323 | 9,351,055 | +0.2% |
| `cat3_rows` | 11,477,566 | 11,417,727 | −0.5% |

No statement costs measurably more than after ISS-sq0b. `pk_lt_50` and `sql_pk_point` are
within the spread of the baseline binary.

**Checks**

- Result rows are identical to `f7fb4a9` on all 25 bench-plan queries and all 12 FTS/JSON plan
  queries.
- Full nextest passed: 1,586/1,586.
- Production lines in `rizzdb-sql` + `rizzdb-query`: 51,743 (milestone baseline 54,169).

