# ADR-0130 — User-defined ENUM types: storage, ordering, OIDs, and catalog evolution

- **Status:** accepted
- **Created:** 2026-12-30
- **Amends:** [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md), [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)
- **Related:** [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

## Context

PostgreSQL applications and migration tools (Alembic, SQLAlchemy `Enum`, Django, `pgx`) rely on
user-defined `ENUM` types (`CREATE TYPE name AS ENUM (...)`) that order values by definition
order rather than lexicographic text order, support `ALTER TYPE ... ADD VALUE [BEFORE | AFTER]`
and `RENAME VALUE` without rewriting existing tables or indexes, and expose stable type OIDs over
the wire and in `pg_catalog`. RizzDB requires `DataType: Copy`, `size_of::<Value>() == 24`,
catalog-free comparison/key encoding in storage and indexes, and backward-compatible WAL and
checkpoint formats ahead of v1 format freeze.

## Decision

1. **Type identity & value representation:**
   - Add `EnumTypeId(u32)` (`id_newtype!`), assigned monotonically from `0` and never reused
     after `DROP TYPE` (tracked via `CatalogLifecycle::enum_dropped`, mirroring `table_dropped` /
     `index_dropped`).
   - Add `DataType::Enum(EnumTypeId)` and `ArrayElemType::Enum(EnumTypeId)`, keeping `DataType`
     `Copy`.
   - Add `EnumVal { type_id: EnumTypeId, sort_order: i64 }` (`Copy`) and `Value::Enum(EnumVal)`,
     keeping `size_of::<Value>() == 24`. `DataType::Enum(a)` admits `Value::Enum(v)` iff
     `v.type_id == a`; `sql_eq` / `sql_cmp` compare enum values only within the same `EnumTypeId`
     by `sort_order`.
2. **Gap-spaced immutable `i64` sort keys & physical storage:**
   - `DataType::Enum(_).physical() == PhysicalType::I64`. Rows, `Column` storage (`ColumnVec::I64`),
     zone maps, primary keys, and ordered secondary indexes store and compare `sort_order: i64`
     directly with zero catalog lookups and zero changes to storage/index engines.
   - Initial labels `0..k` receive `sort_order = (i + 1) * ENUM_SORT_STEP`, where
     `ENUM_SORT_STEP: i64 = 1 << 40`.
   - `ADD VALUE` appends at `last + ENUM_SORT_STEP` (or `ENUM_SORT_STEP` if empty), prepends
     `BEFORE` first at `first - ENUM_SORT_STEP`, and inserts between `(lo, hi)` at
     `lo + (hi - lo) / 2` (up to 40 consecutive bisections between two adjacent labels; returns
     `InvalidValue` if `hi - lo <= 1` rather than mutating stored keys).
   - `ADD VALUE` and `RENAME VALUE` are O(1) metadata-only catalog updates requiring no table or
     index rewrites. `pg_enum.enumsortorder` (`float4`) maps `sort_order as f64 / ENUM_SORT_STEP as f64`.
3. **Arrays ([ADR-0104](0104-native-binary-arrayval-order-preserving-array.md) extension):**
   - `ArrayElemType::TAG_ENUM = 17`. When `elem_tag == TAG_ENUM`, the `ArrayVal` header stores a
     4-byte LE `EnumTypeId` immediately after the 4-byte fixed prefix (`[17, ndim, flags, 0,
     type_id: u32]`), before `dims` and `lbounds`, preserving `EnumTypeId` even for empty arrays.
     Non-null elements are 8-byte LE `sort_order: i64`.
4. **PostgreSQL wire OIDs:**
   - Reserve `ENUM_OID_BASE: i32 = 200_000`. Scalar enum `id` maps to `ENUM_OID_BASE + id * 2`,
     and its array type maps to `ENUM_OID_BASE + id * 2 + 1`. `from_pg_oid` inverts this range
     deterministically without colliding with built-in PostgreSQL OIDs (`< 16384`) or `pg_catalog`
     64-bit relation/namespace OIDs (`>= 1 << 48`).
5. **WAL, checkpoints & transactional DDL:**
   - Bump `CATALOG_KIND_VERSION_13 = 13` (reading v1..v12 unchanged) with `CatalogChange` variants
     `CreateEnum(EnumDef)` (tag `33`), `AlterEnum(EnumDef)` (tag `34`), and
     `DropEnum { id, name }` (tag `35`), `DataType` tag `17` + `u32`, and `Value` tag `23` +
     `u32` + `i64`.
   - Persist `enums` and `enum_dropped` in `DurableMeta` / checkpoints so dropped IDs never
     recycle across checkpoints or reopens.
   - `DROP TYPE RESTRICT` rejects dropping an enum referenced by any live table column (including
     `Array(Enum(id))`) or view (`ViewDep::Enum(id)`); `DROP TYPE CASCADE` drops dependent
     columns/views. All enum DDL participates in transactional staging and savepoint rollback.

## Alternatives considered

- **Compact `u32` ordinal renumbered on `ADD VALUE BEFORE`:** forces rewriting every referencing
  table and index on `ALTER TYPE ... ADD VALUE BEFORE`, violating PostgreSQL O(1) evolution.
- **PostgreSQL `float4` sort order + opaque `enumoid`:** requires a catalog lookup (`Oid ->
  float4`) on every comparison and index probe, breaking catalog-free storage/index ordering.
- **Storing label text in rows:** breaks definition-order index scans, zone-map pruning, and
  O(1) `RENAME VALUE`.

## Consequences

- `Lsm`, `Column`, zone maps, PKs, ordered secondary indexes, and `VERIFY` support `ENUM`
  automatically via `PhysicalType::I64`.
- Existing rows and indexes never rewrite on `ADD VALUE` or `RENAME VALUE`.
- More than 40 consecutive `ADD VALUE BEFORE/AFTER` insertions into the exact same adjacent gap
  fail cleanly instead of silently reordering; if needed later, an explicit table-rewrite
  compaction command can re-space sort keys without changing the on-disk representation.
- Text/wire formatting requires catalog lookup (`EnumDef::label_of(sort_order)`), handled in the
  SQL/pgwire layer.

## Amendments

### 2026-12-30

Wired user-defined `ENUM` types through SQL parsing, binding, execution, `pg_catalog`, `pgwire`,
and `COPY`:

- **Catalog lookup threading:** `Resources::enum_def` carries transaction-visible `EnumDef` lookup
  into expression evaluation, casts (`CastRegistry::cast_scalar_with_enums`), JSON/string
  formatting, aggregates, and `DEFAULT`/`CHECK` coercion without adding global state.
  `Txn::statement()` lazily wraps active statement resources in `EnumOverlayResources` (forwarding
  all `Resources` methods including `as_any()`, zero allocation when no live enums exist), and
  `rizzdb-server` captures a point-in-time `EnumSnapshot` for extended `Bind`, suspended/streaming
  portals, and `COPY TO`/`COPY FROM` (both text and binary wire formats encode UTF-8 label bytes).
- **`pg_catalog` & `SQLSTATE` parity:** Materialized `pg_catalog.pg_enum`, live enum base
  (`typtype = 'e'`, `typcategory = 'E'`) and array (`_name`, `typcategory = 'A'`) rows in
  `pg_catalog.pg_type`, and `udt_schema`/`udt_name` in `information_schema.columns`. Aligned error
  codes with PostgreSQL (`42710` duplicate type/label, `22023` missing neighbor/old label, `55000`
  `enum_first`/`enum_last` on empty enum, `42883` cross-enum comparison, `22P02` invalid label) and
  extended `DROP TYPE ... CASCADE` to drop dependent secondary indexes, `CHECK` constraints, and
  foreign keys atomically before dropping referencing columns.
