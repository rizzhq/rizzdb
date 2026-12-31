# ADR-0062 — Unified SQL Binder, SlotId IR, and TypeCoercion Analyzer

- **Status:** accepted
- **Created:** 2026-12-14
- **Amended by:** [ADR-0068](0068-one-from-clause-namespace-in-bindscope.md), [ADR-0069](0069-one-bound-aggregate-plan-for-grouped-selects.md), [ADR-0074](0074-correlated-subqueries-run-from-their-one-bound.md), [ADR-0076](0076-column-names-of-the-parsed-ast-are-resolved-only.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0084](0084-type-and-value-agreement-oracle-in-testing.md), [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md), [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md), [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)

## Context

Five separate column-resolution and type-inference passes accumulated across `rizzdb-sql`
(`describe.rs`, `binder.rs`) and `rizzdb-query` (`expr_eval.rs`, `vec_expr.rs`, `subquery.rs`).
Because each pass re-walked raw `SqlExpr` ASTs with string `ColRef` names and local typing
switches, fixing a coercion or scoping edge case in one path repeatedly left sibling paths out of
sync and forced correlated subqueries to rely on fragile synthetic column renames.

## Decision

Introduce a single typed frontend IR and coercion pass in `rizzdb-sql` (`ir.rs` and `coercion.rs`,
sitting below storage and transaction crates per [ADR-0041](0041-foundation-crate-and-index-crate.md)):

1. **Integer slot binding (`SqlBinder` -> `BoundSelect` / `TypedExpr`):** Every resolved column
   reference becomes a `ColumnBinding { scope: ScopeId, slot: SlotId, depth: u16, data_type }`
   (`depth == 0` for the active scope; `depth > 0` for enclosing outer query scopes, recorded in
   `BoundSelect::outer_refs`). Post-bind planning, vectorized compilation (`vec_expr`), and typed
   row evaluation (`eval_typed_expr`) index slots by integer `SlotId` with zero string lookups.
2. **Tri-state static typing (`ExprType`):** Every `TypedExpr` carries `ExprType::{Known(DataType),
   Null, Unknown}`. Untyped `NULL` literals unify cleanly with typed sibling branches, whereas
   genuinely `Unknown` expressions (unconstrained `$N` parameters, unresolved virtual columns,
   opaque subqueries) never trigger speculative casts.
3. **Single idempotent `TypeCoercer` pass:** Walks bound IR once using canonical `rizzdb-core`
   coercion primitives (`BinaryTypeCoercer`, `select_common_type_opt`, `CastTarget`):
   - Inserts explicit `TypedExpr::Cast` nodes on mismatched `CASE`, `COALESCE`, `GREATEST`, and
     `LEAST` branches (preserving mixed-scale decimals without unnecessary re-casts and using
     `CastTarget::UnboundedNumeric` when wide decimals exceed `DECIMAL(38, 19)`).
   - Coerces only **lossless** comparison literals (`Value::try_coerce_cmp_literal`) and never
     inserts lossy `Int64 -> Float64` casts inside `Cmp` (preserving exact `sql_cmp_mixed`
     comparisons above `2^53` per [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)).
   - Unifies `UNION [ALL]` output schemas column-by-column and inserts explicit arm casts.
   - Recomputes `BoundSelect::output_schema` so `DESCRIBE`, empty-result metadata, logical
     planning, vectorized evaluation, and row evaluation observe identical output types.

## Alternatives considered

- **Keep string-named `SqlExpr` and share only a helper function:** Still leaves correlated
  subqueries, derived tables, and vectorized compilation doing repeated string lookups and
  vulnerable to alias shadowing.
- **Insert unconditional `Int64 -> Float64` casts in `TypeCoercer` for mixed comparisons (as in
  float widening):** Rejected because `i64 as f64` loses precision above `2^53`, breaking exact
  PostgreSQL numeric comparison semantics (`9007199254740993 != 9007199254740992.0`).

## Consequences

- `describe.rs`, `expr_eval.rs`, `vec_expr.rs`, and `subquery.rs` all share one expression-typing
  table and one coercion lattice, eliminating cross-path typing drift.
- `ColumnBinding { scope, slot, depth }` and `BoundSelect::outer_refs` provide the exact algebraic
  coordinates needed for IR subquery decorrelation and physical-plan optimization rules.
- Any new SQL scalar function or type rule is added once in `rizzdb-core::semantics` /
  `TypedExpr::infer_func_type` instead of five separate crates/modules.

## Amendments

### 2026-12-14

- **Canonical value semantics & cast registry in `rizzdb-core::semantics`:** Consolidated
  `SqlSetKey` (single `PartialEq`/`Eq`/`Hash` wrapper over `sql_set_eq`/`sql_set_hash`),
  `f64_rounding_i64_range`/`i64_rounds_to_f64`, `BinaryTypeCoercer` / `select_common_type` /
  `select_common_type_opt`, and `CastTarget` / `CastContext` / `CastRegistry` (supporting scalar
  casts, `ColumnTypeBound`, `UnboundedNumeric`, and recursive `CastTarget::Array` with budget and
  cancellation callbacks) into `crates/rizzdb-core/src/semantics.rs`.
- **Retired AST array-cast shims & enforced via `xtask`:** `SqlExpr::Cast` carries `CastTarget`
  directly, retiring synthetic `PG_CAST_ARRAY`, `PG_CAST_ARRAY_NUMERIC`, and `PG_CAST_NUMERIC`
  nodes. A fixture-tested `canonical_semantics` rule in `tools/xtask` rejects duplicate set-key
  wrappers, legacy cast shims, and ad-hoc lossy `Value::float(... as f64)` casts outside
  `rizzdb-core`.

### 2026-12-14

- **One row binder for DML (`rizzdb_sql::row_bind`):** `DEFAULT`, `VALUES`, `CHECK`, `UPDATE
  SET`, `RETURNING` and `ON CONFLICT` expressions bind through `RowBinder` against a scope of
  the row's live columns, qualified by the table's name, with the `EXCLUDED` row as a `NATURAL`
  right side (reachable only qualified). The clause restrictions (columns outside the row,
  qualifiers, aggregates, subqueries, parameters) are checked there once, with the clause named
  in the error; the bound expression carries the `(EXCLUDED?, ColumnId)` it reads per slot.
- **`RETURNING` is bound once** for both its description and its evaluation
  (`bind_returning`); `DESCRIBE` of a `RETURNING` list reports the same errors as execution.
- **DML fast paths use the binder's name rule:** a one-row `UPDATE`/`DELETE` by key is found by
  `key_lookup::point_key` (so `t.id = 1` qualifies, as in `SELECT`), and the target scan outputs
  the first column of the bound filter. A `DROP COLUMN` blocked by a `CHECK` asks the bound
  expression which columns it reads.
- **`SqlBinder::bind_expr_lent`** binds against a scope lent for the call, so a statement's
  row scope is built once and never copied per expression.

### 2026-12-15

A string literal among the result branches of `CASE`, `COALESCE`, `GREATEST` and `LEAST` has no
type of its own (PostgreSQL's `unknown`): `TypeCoercer` takes the common type of the typed
branches and casts the literal to it, so `coalesce('2', 1)` is `2::int8` and `coalesce('abc', 1)`
fails as the cast does (SQLSTATE 22P02); with only literal branches the type is text. Before,
the literal kept text while the expression was described as the typed branches' type, so binary
clients misread the value and the vectorized path reached an unreachable arm. A text parameter
value is substituted as a literal, so it resolves the same way (PostgreSQL's unspecified parameter
type). `'name'::regclass` for a name that is no relation fails with SQLSTATE 42P01 instead of
returning the text under an `int8` description.

### 2026-12-15

- **Branch types that cannot be matched fail when bound.** Typed result branches of `CASE`,
  `COALESCE`, `GREATEST` and `LEAST` without a common type (`float8` and `text`, `int8` and
  `bool`) fail with `InvalidQuery` ("CASE types float8 and text cannot be matched"), as in
  PostgreSQL, whichever branch would run; untyped string literals still take their siblings'
  type. They were described as `int8` and returned whichever branch's value ran.
- **`NULLIF` with an untyped string literal** casts the literal to the other operand's type
  (`NULLIF(price, '2.125')` compares decimals; `NULLIF(1, 'a')` fails as an invalid integer).

### 2026-12-20

Untyped SQL string literals (`'...'`, PostgreSQL `unknown`) now take the other operand's concrete
type across all comparison contexts in `SqlBinder` (`=`, `<>`, `<`, `<=`, `>`, `>=`, `IS [NOT]
DISTINCT FROM`, `IN (...)`, `BETWEEN ... AND ...`, `ANY`/`ALL` lists, `NULLIF`, simple `CASE expr
WHEN ...`, and `expr IN (SELECT ...)`):

- **Bind-time parsing (`DataType::parse_untyped_cmp_literal`):** Valid literals fold directly into
  typed `TypedExpr::Literal` values so primary-key, ordered-index, and bitmap pushdowns work
  transparently (`WHERE id = '5'`). Invalid syntax (`22P02`) and out-of-range values (`22003`)
  fail at bind time even on empty tables or short-circuited branches (`WHERE false AND id = 'x'`),
  matching PostgreSQL. For `Decimal`, natural scale is preserved (`Decimal::parse_untyped`) without
  assignment rounding so `numeric(10, 2) = '1.234'` evaluates `false`.
- **Strict typed comparisons preserved:** Typed `TEXT` columns, parameters, and explicit `'...'::text`
  / `TEXT '...'` literals remain strictly typed and are not implicitly cast in comparisons.
- **Catalog special case deleted:** The `pg_catalog`-only OID literal rewrite (`oid_slots`,
  `CatalogLookup::oid_column`, `is_catalog_oid_col`) is removed; `pg_catalog` OID comparisons now
  work through the same general rule.

### 2026-12-20

Clarified the `Alternatives considered` note on mixed `Int64`/`Float64` comparisons (`DIFF-21`,
`keep`): PostgreSQL promotes `int8` to `float8` in `int8 = float8` (so
`9007199254740993 = 9007199254740992.0::float8` evaluates to `true` in PostgreSQL, whereas
`9007199254740993 = 9007199254740992.0` compares against `numeric` and evaluates to `false`).
RizzDB intentionally keeps exact mathematical comparison via `sql_cmp_mixed` across `Int64` and
`Float64` above $2^{53}$ (`9007199254740993 = 9007199254740992.0::float8` evaluates to `false`),
avoiding silent precision loss in mixed numeric predicates.

### 2026-12-14 — [ADR-0068](0068-one-from-clause-namespace-in-bindscope.md)

Consolidates `FROM`-clause namespace scoping (`NATURAL JOIN`, `SEMI`/`ANTI` closing, wildcard expansion) and `Describe` into `BindScope`.

### 2026-12-14 — [ADR-0069](0069-one-bound-aggregate-plan-for-grouped-selects.md)

Decomposes grouped `SELECT`s into `AggregatePlan` / `PlanAgg` over bound `TypedExpr` slots inside `SqlBinder`.

### 2026-12-14 — [ADR-0074](0074-correlated-subqueries-run-from-their-one-bound.md)

Binds correlated subqueries, `LIMIT`/`OFFSET` expressions, and `FROM` alias lists once into `BoundSelect`.

### 2026-12-15 — [ADR-0076](0076-column-names-of-the-parsed-ast-are-resolved-only.md)

Confines parsed-AST column-name resolution exclusively to `rizzdb-sql`.

### 2026-12-15 — [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)

Finalizes all parameter/`NULL` types in `rizzdb_sql::bind` (`check_final_types`) and makes parser AST types `pub(crate)`.

### 2026-12-15 — [ADR-0084](0084-type-and-value-agreement-oracle-in-testing.md)

Checks `Describe` output types and nullability against executed `ResultSet`s in `testing` builds and rejects indeterminate untyped expressions.

### 2026-12-22 — [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md)

Integrates PostgreSQL 3-tier `CoercionContext` and exact-scale `Decimal` parameter binding (`bind_param_value`) into `SqlBinder` and `TypeCoercer`.

### 2026-12-22 — [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md)

Enforces bind-time subquery/set-op column-arity checks and strict boolean `CASE WHEN` condition typing in `SqlBinder`.

### 2026-12-30 — [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)

Defers untyped string-literal comparisons against `TIMESTAMPTZ` to runtime `Cast` nodes so prepared plans obey the session `TimeZone`.
