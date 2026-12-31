---
id: ADR-0131
title: "Partial and expression ordered indexes: IR, purity, WAL codec, and implication"
status: accepted
created: 2026-12-30
issues: [IS-tp5z]
---

# ADR-0131 — Partial and expression ordered indexes: IR, purity, WAL codec, and implication

## Context

PostgreSQL applications and ORMs rely on partial indexes (`CREATE [UNIQUE] INDEX ... WHERE pred`)
and expression indexes (`CREATE [UNIQUE] INDEX ... (lower(email))`, `((a + b))`) for soft-delete
uniqueness, case-insensitive lookups, computed sort orders, reflection, planner pruning, and
`INSERT ... ON CONFLICT` inference. Maintaining these indexes across live writes, MVCC overlays,
online background builds, WAL crash recovery, and offline `VERIFY` requires deterministic
evaluation at the storage/transaction layer without breaking `ADR-0058` Layer 0
PostgreSQL-agnosticism, `#![no_std]` in `rizzdb-core`, or existing plain-index binary encodings.

## Decision

1. **Typed `ColumnId`-bound IR in `rizzdb-core`:** Replace `IndexKind::Ordered`'s `columns: Vec<ColumnId>`
   with `keys: Vec<IndexKey>`, `desc: Vec<bool>`, `unique: bool`, and `predicate: Option<IndexExpr>`,
   where `IndexKey` is `Column(ColumnId)` or `Expr { expr: IndexExpr, data_type: DataType }`.
   Parenthesized single columns `(col)` normalize to `IndexKey::Column`. Expression keys encode as
   nullable `IndexColumn`s. Using `ColumnId` (never raw SQL text) keeps `RENAME COLUMN`,
   `DROP COLUMN`, `TRUNCATE`, and `ALTER TABLE` slot remapping structurally sound.
2. **Strict `IMMUTABLE` contract (`42P17`) & pure evaluator in `rizzdb-funcs`:** A single-authority
   immutability allowlist in `rizzdb-core::schema::index_expr` rejects subqueries, aggregates,
   window functions, parameters, `STABLE`/`VOLATILE` functions, session-timezone casts, and
   `EnumDef`-label casts with `SchemaErrorKind::InvalidObjectDefinition` (`42P17`), and rejects
   expressions in `INCLUDE` with `0A000`. A deterministic pure evaluator in
   `rizzdb-funcs::index_eval` (consumed by `rizzdb-index` and `rizzdb-store`) evaluates index
   expressions and predicates with a fixed UTC, catalog-free context.
3. **Predicate-first maintenance:** `predicate` is evaluated before key expressions; `FALSE` or
   `NULL` skips key evaluation, key-length checks, and uniqueness claims (releasing claims on
   `TRUE -> FALSE/NULL` transitions). All columns referenced in keys, expressions, or predicates
   are exposed by `IndexDef::referenced_columns()` for `Patch` tracking, blob resolution,
   online backfill projection, and `DROP COLUMN` / `ALTER COLUMN TYPE` checks.
4. **WAL & checkpoint codec (`CATALOG_KIND_VERSION_14 = 14`):** Plain ordered indexes keep kind
   tags `2` (all ASC) and `4` (any DESC) byte-for-byte unchanged. Partial and/or expression ordered
   indexes serialize with kind tag `6`, gated by v14.
5. **`pg_catalog`, planner implication & `ON CONFLICT`:** `pg_index` reports `indkey = 0` for
   expression slots, `indoption` `0x0003` (`INDOPTION_DESC | INDOPTION_NULLS_FIRST`) for `DESC`, and deparsed `indexprs` / `indpred`;
   partial and expression unique indexes are excluded from `pg_constraint` and FK backing. A shared
   strong 3VL implication checker (`query_filter => idx_pred`) gates both planner partial-index
   selection and targeted `ON CONFLICT (...) [WHERE ...]` arbiter inference, while untargeted
   `ON CONFLICT DO NOTHING` enforces all matching partial/expression unique indexes.

## Alternatives considered

- **Storing raw SQL text on `IndexKind::Ordered`:** Breaks silently on `RENAME COLUMN` and would
  force the SQL parser into Layer 0 (`rizzdb-index`/`rizzdb-txn`), violating `ADR-0058`.
- **Keeping `columns: Vec<ColumnId>` with dummy `ColumnId::ZERO` sentinels:** Error-prone at every
  downstream match site (`choose.rs`, `join`, `fk`, `pg_catalog`, `verify`); replacing the field
  forces compile-time auditing.

## Consequences

- `rizzdb-index` and `rizzdb-store` gain a dependency on `rizzdb-funcs` (which depends only on
  `rizzdb-core` and has zero `loom`/synchronization hazards).
- `ALTER COLUMN TYPE` re-binds and re-validates affected partial/expression indexes against the new
  column type during table rewrite.
- Revisit if full-table covering `INCLUDE (col)` storage or custom collation/opclass support is
  added later.

## References

- `refs/postgres/src/backend/commands/indexcmds.c` (`CheckPredicate`, `ComputeIndexAttrs`)
- `refs/postgres/src/include/catalog/pg_proc.dat` (`provolatile` flags)
- `refs/postgres/src/backend/executor/execIndexing.c` (`ExecInsertIndexTuples`)
- `refs/postgres/src/backend/utils/adt/ruleutils.c` (`pg_get_indexdef`)
- `refs/postgres/src/backend/optimizer/util/predtest.c` (`predicate_implied_by`)
- `refs/postgres/src/backend/optimizer/util/plancat.c` (`infer_arbiter_indexes`)
- `refs/cockroach/pkg/sql/opt/partialidx/implicator.go`
- `refs/cockroach/pkg/sql/opt/optbuilder/mutation_builder_arbiter.go`
