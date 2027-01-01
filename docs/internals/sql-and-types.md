# SQL Frontend, Type System & Session State

This specification describes RizzDB's SQL dialect boundary, logical-to-physical type system, schema
evolution rules, frontend parser and binder (`rizzdb-sql`), session state machine (`rizzdb-query`),
and virtual `pg_catalog` / `information_schema` layer. For query planning and execution, see
[query-execution.md](query-execution.md); for wire protocol and security boundaries, see
[server-and-security.md](server-and-security.md).

## 1. Layered SQL Dialect & PostgreSQL Compatibility Boundary

RizzDB enforces a strict three-layer separation so PostgreSQL compatibility accelerates ecosystem
adoption without leaking wire or catalog assumptions into storage ([ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md)):

| Layer | Crates | Responsibility |
| --- | --- | --- |
| **Layer 0 — Engine core** | `rizzdb-wire`, `rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-store`, `rizzdb-index`, `rizzdb-seg`, `rizzdb-txn` | PostgreSQL-agnostic MVCC, LSM/column storage, and derived indexes. No PostgreSQL OIDs (except pure formatting helpers on `DataType`), catalog views, or wire framing enter this layer. |
| **Layer 1 — RizzDB SQL** | `rizzdb-sql`, `rizzdb-funcs`, `rizzdb-exec` | One coherent SQL dialect rooted in standard SQL + PostgreSQL conventions (`$1`, `::`, `->`/`->>`, `ILIKE`, `ON CONFLICT`, `RETURNING`, `COPY`) plus syntactically non-conflicting HTAP/Search extensions (`WITH (storage = 'column')`, `USING BITMAP (... BANDS ...)`, `USING FULLTEXT`, `fts_match()`, `bm25()`). No competing dialect flags. |
| **Layer 2 — PG adapter** | `rizzdb-query`, `rizzdb-server` | Default `pgwire` v3.0 protocol, virtual `pg_catalog`/`information_schema`, PG catalog helper functions (`format_type`, `pg_get_indexdef`, `to_regtype`, `::regclass`), and session GUC/pooler handling. |

**Lexical & identifier rules ([`rizzdb-sql/src/lexer.rs`](../../crates/rizzdb-sql/src/lexer.rs)):** Unquoted identifiers fold to ASCII
lowercase (`parse_ident`); double-quoted identifiers preserve exact case and reject empty `""`; all
catalog, column, alias, CTE, and index lookups compare with exact (`==`) matching. Supports PG 16+
radix integer literals (`0x`/`0o`/`0b`), `_` digit separators, trailing-junk rejection, `E'...'`/
`e'...'` escapes, and scientific-notation literals (exact `Decimal` when representable, else `Float64`).

**Intentional dialect contracts (documented PostgreSQL differences):**
- **Floats & numeric precision:** `-0.0` canonicalizes to `+0.0` and all NaNs to one positive NaN;
  ordering/equality use `f32::total_cmp`/`f64::total_cmp` (`NaN = NaN`, `NaN > +Infinity`). Mixed
  `Int64` vs. `Float64` comparisons use exact `sql_cmp_mixed` above $2^{53}$. Every `Decimal`
  expression value carries its static type's exact scale: `/` uses `max(s1, s2, 16)` places;
  `AVG(Decimal(p, s))` uses `Decimal(38, min(max(s, 16), 38 - (p - s)))`; bare `::numeric` preserves
  decimal types, gives integers `Decimal(38, 0)`, and gives text/float/JSON/params `Decimal(38, 16)`.
  `SUM(int2|int4|int8)` accumulates in `i128` and returns `int8` (`22003` overflow); `SUM(float4)`
  returns `float4`; `AVG(int*|float*)` returns `float8`.
- **Strings, JSON & limits:** `CHAR(n)` pads on write and compares/measures as `Text` (`OID 25`,
  not blank-ignoring `bpchar`); `VARCHAR(n)` enforces bounds while reporting `OID 25`; string order
  is C-locale UTF-8 byte order; `JSON`/`JSONB` share one canonical representation supporting `=`;
  `LIMIT` requires an integer; DML rejects lossy float/decimal-to-int and int-to-text assignments
  without explicit casts.
- **Explicit non-goals (rejected with `0A000` / schema errors):** physical `ctid`/`VACUUM`,
  `PL/pgSQL` procedures/triggers, C `.so` extensions, and `SERIALIZABLE` SSI (engine provides
  Snapshot Isolation + FCW + `SELECT ... FOR UPDATE/SHARE`; see [mvcc-and-transactions.md](mvcc-and-transactions.md)).

## 2. Type System & Single Type-Dispatch Point

`rizzdb-core` separates logical SQL types (`DataType: Copy`) from physical storage/kernel types
(`PhysicalType`) and parameterless kinds (`TypeKind`). `Value` is compile-time asserted to
`size_of::<Value>() == 24` ([`crates/rizzdb-core/src/value.rs`](../../crates/rizzdb-core/src/value.rs)). All type-specific dispatch lives
solely in `rizzdb_core::types`: `DataType::physical()`, `admits(&Value)`, `decimal(p, s)`,
`Value::physical()`, `from_physical`, capability predicates (`is_key_type`, `is_index_type`,
`is_bandable`, `is_ordered_index_type`, `is_orderable`), aggregate typing/finishers (`sum_type`,
`avg_type`, `sum_finish`, `avg_finish`), and PG OID/name helpers (`pg_oid`, `pg_type_name`,
`from_pg_oid`). `Value` intentionally has no `data_type()` method (callers use `DataType::admits` or `Value::kind()`).
Other crates dispatch on `PhysicalType` or delegate here; `cargo xtask` enforces exhaustive
wildcard-free `value_bytes` and `columns_bytes` estimators ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).

| Logical `DataType` | `PhysicalType` | PG OID (Array) | WAL Type / Value Tag | Ordering & Key Notes |
| --- | --- | --- | --- | --- |
| `Int16` / `Int32` / `Int64` | `I16` / `I32` / `I64` | `21`/`23`/`20` (`1005`/`1007`/`1016`) | `9`/`10`/base · `14`/`15`/base | 2/4/8B sign-flipped BE keys; width-preserving arithmetic (`22003` overflow). |
| `Float32` / `Float64` | `F32` / `F64` | `700`/`701` (`1021`/`1022`) | `11`/base · `16`/base | Canonical `+0.0`/NaN; `total_cmp`; accepts `'NaN'`/`'Infinity'`/`'-Infinity'`, `round_ties_even`. |
| `Bool` | `Bool` | `16` (`1000`) | base | 3VL predicates (`WHERE`/`HAVING`/`ON` require `Bool` or `NULL`). |
| `Decimal { precision, scale }` | `I64` (`p ≤ 18`), `I128` (`19..=38`) | `1700` (`1231`) | base + `p,s` · `6` (`i64`) / `10` (`i128`) | `MAX_NARROW_DECIMAL_PRECISION = 18`; 8B or 16B sign-flipped BE keys; exact 128/256-bit math; assignment rounds half-away-from-zero. |
| `Date` | `I64` | `1082` (`1182`) | base · `7` (`i32` days) | Proleptic Gregorian `0001-01-01`..`9999-12-31` (Hinnant algorithm, days since 1970-01-01). |
| `Timestamp` | `I64` | `1114` (`1115`) | base · `8` (`i64` µs) | Microseconds since `1970-01-01T00:00:00` without TZ; space separator in text output. |
| `Timestamptz` | `I64` | `1184` (`1185`) | `14` · `18` (`i64` UTC µs) | Distinct `Value::Timestamptz(TimestampMicros)`; session-TZ text I/O; PG 2000-01-01 binary epoch. |
| `Time` | `I64` | `1083` (`1183`) | `16` · `21` (`i64` µs) | `TimeMicros` in `0..=86_400_000_000` (`00:00:00`..`24:00:00`); full PK/bitmap/ordered/index-only support. |
| `Interval` | `Interval` | `1186` (`1187`) | `15` · `22` (16B LE) | `{ micros: i64, days: i32, months: i32 }`; compared/hashed/indexed by `span_micros: i128` (`1 mo = 30 d = 720 h`). `is_ordered_index_type = true`, `is_key_type = false` (non-injective). |
| `Uuid` | `I128` | `2950` (`2951`) | `13` · `17` (16B) | `Value::Uuid([u8; 16])`; order-preserving bijection `(u128::from_be_bytes(b) ^ (1<<127)) as i128`; `gen_random_uuid()` via `Resources::random_u64`. |
| `Text` / `Bytes` | `Text` / `Bytes` | `25`/`17` (`1009`/`1001`) | base / blob `11`,`13` | C-locale UTF-8 / raw bytes; out-of-row `.blb` above threshold ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)). |
| `Json` (`JSON`/`JSONB`) | `Json` | `114` (`199`) | base / blob `12` | Pure-Rust streaming normalizer + `TrackedVec`-backed `JsonTape` ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)); sorted keys, last key wins, exact numeric lexemes; `->`/`->>`/shredded subcolumns. |
| `Enum(EnumTypeId)` | `I64` | `200_000 + 2*id` (`+1`) | `17 + u32` · `23 + u32 + i64` | `EnumVal { type_id, sort_order }`; gap-spaced `ENUM_SORT_STEP = 1 << 40`; catalog-free storage/index ordering. |
| `Array(ArrayElemType)` | `Array` | per-elem (`1000..`) | `12 + elem` · `19` / blob `20` | Binary `ArrayVal(Arc<[u8]>)`; up to 6 rectangular dims; `Array(Json)` non-orderable. |

- **`Interval` & `Time` arithmetic:** `date ± interval` promotes to midnight `Timestamp`;
  `timestamp`/`timestamptz ± interval` add calendar months (end-of-month clamped), days, and µs
  (DST-aware wall-clock for `timestamptz`); `timestamp - timestamp` applies `justify_hours`;
  `time ± interval` wraps mod 24h; `interval *|/` numeric cascades fractional months (`30d`) and
  days (`86400s`) down only; `date_bin(stride, source, origin)` rejects `stride.months != 0`
  (`0A000`) and `stride <= 0` (`22008`), flooring toward `-infinity`. Columnar chunks use
  `Encoding::Interval = 15` with `ZoneValue::Int128(span_micros)`.
- **Binary `ArrayVal` & order-preserving keys ([`array.rs`](../../crates/rizzdb-core/src/array.rs), [`array_val.rs`](../../crates/rizzdb-core/src/array_val.rs), [`key.rs`](../../crates/rizzdb-core/src/key.rs)):**
  Layout: `[elem_tag: u8, ndim: u8, flags: u8 (bit 0 = has_nulls), reserved: u8 = 0]`, followed for
  `TAG_ENUM = 17` by 4B LE `EnumTypeId`, then `ndim` LE `u32` dims, `ndim` LE `i32` lower bounds,
  optional `ceil(nitems / 8)` LSB-first validity bitmap, and row-major non-null payloads (`1+16`B
  `(scale, i128)` `Decimal`, 8B `Enum`/`Time`, 16B `Interval`, `u32 len + bytes` variable types).
  Out-of-row `.blb` uses `BlobKind::Array = 4` (`TAG_BLOB_ARRAY = 20`). Every constructor and
  decoder enforces `dim > 0 && lb.checked_add(dim).is_some()` (matching `ArrayVal::dim_upper` and
  PG `ArrayCheckBoundsSafe`), and text array parsing polls cancellation every `CANCEL_SCAN_STRIDE`
  characters during whitespace trimming and dimension-header scanning. Comparison matches PG
  `array_cmp`: row-major element-wise via `ArrayVal::cmp_mixed_in_tz` with inner `NULL` **LAST**
  (`NULL > non-NULL`), mixed-scale `NUMERIC[]` via `Decimal::cmp_mixed`/`canonical_key()`, then
  `nitems`, `ndim`, `dims`, `lbounds`; `Array(Timestamptz)` is isolated from `Array(Date|Timestamp)`
  (`42883`). [`key.rs`](../../crates/rizzdb-core/src/key.rs) encodes non-JSON arrays prefix-freely:
  `0x01` + self-delimiting element or `0x02` (null), `0x00` terminator, `ndim`, BE `dims`,
  sign-flipped BE `lbounds` (`!b` for `DESC`). `parse_pg_array` strictly requires `{...}`
  (whitespace parsing is confined to 1D 0-based `int2vector` OID `22` / `oidvector` OID `30`).
- **User-defined `ENUM` types (`EnumDef`, `EnumTypeId`):** Monotonic IDs from `0`, never recycled
  (`CatalogLifecycle::enum_dropped`). `EnumTypeId::MAX_RAW` (`((i32::MAX - ENUM_OID_BASE - 1) / 2)`)
  bounds raw IDs via `EnumTypeId::try_new` at every untrusted boundary (WAL/catalog codec,
  `ArrayVal::from_bytes`, `DataType::from_pg_oid`, DDL allocation, and `ENUM_*` functions), keeping
  `ENUM_OID_BASE = 200_000` scalar (`+ id * 2`) and array (`+ id * 2 + 1`) OIDs bijective and
  overflow-free inside `200_000..=i32::MAX`. Initial labels `0..k` get `(i + 1) * ENUM_SORT_STEP`
  (`1 << 40`); `ALTER TYPE ... ADD VALUE` appends (`+ STEP`), prepends (`- STEP`), or bisects
  `lo + (hi - lo) / 2` (40 bisections/gap; fails with `InvalidValue` if `hi - lo <= 1`). `ADD VALUE`
  and `RENAME VALUE` are $O(1)$ metadata-only updates (zero table/index rewrites). `Resources::enum_def`
  (`EnumOverlayResources` on active `Txn::statement()`, `SnapshotEvalResources` required by
  `CompiledTableConstraints` across `COPY FROM STDIN` and `Database::bulk_load`, and `EnumSnapshot`
  for portals/`COPY`) threads transaction-visible label lookup into fail-closed formatting
  (`try_format_text_with_enums`, `try_format_pg_text_with_enums`, `value_to_json_with_enums`),
  `CastRegistry::cast_scalar_with_enums`, `DataType::bind_param_value_with_ctx`, `TRUNCATE`, and
  wire codecs without globals (failing closed with `Error::InvalidValue` rather than fabricating
  `"enum(id:ord)"`). Internal SQL deparsing (`DataType::write_sql_type_with_enums`,
  `Value::write_sql_literal_with_enums`, `pg_get_indexdef`, `TRUNCATE`) unconditionally qualifies
  user-defined enums via `EnumDef::qualified_sql_name()` (including `public.<name>`) so re-binding
  is independent of `search_path`. `DROP TYPE RESTRICT` rejects live column (`Array(Enum)` included)
  or view (`ViewDep::Enum`) refs; `CASCADE` atomically drops dependent indexes, `CHECK`s, FKs,
  columns, views.

## 3. Session `TimeZone` & Embedded IANA TZDB

`rizzdb-core` implements a `#![no_std]`, zero-`unsafe` RFC 8536 TZif v2/v3 + POSIX TZ parser over
the static `jiff-tzdb` table (zero transitive deps, zero proc-macros, no host filesystem I/O;
[ADR-0011](../adr/0011-deterministic-io-and-simulation.md),
[ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md),
[ADR-0117](../adr/0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)). `TimeZone`
([`crates/rizzdb-core/src/types/timezone.rs`](../../crates/rizzdb-core/src/types/timezone.rs)) stores `Utc`, `Fixed(i32)` (seconds east of UTC), or
`Arc<TzifZone>` (pre-parsed 64-bit transitions + local types + POSIX footer), giving $O(1)$ clones
and $O(\log T)$ allocation-free lookups. String specs (`SET TIME ZONE 'str'`, `AT TIME ZONE`, 3-arg
`date_trunc`) resolve case-insensitive IANA zones, PG abbreviations, and POSIX TZ (`+` = west, `-` =
east); numeric/`INTERVAL` `SET TIME ZONE` and `TIMESTAMPTZ` literal offsets use ISO sign (`+` =
east, displayed as POSIX `<-05>+05` in `SHOW TimeZone`). Ambiguous fall-back wall times pick
standard time; spring-forward gaps shift forward by the DST jump. `Resources::time_zone(&self)`
propagates the session zone explicitly ([ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md));
untyped string comparisons against `TIMESTAMPTZ` compile to runtime `Cast` nodes so cached plans
honor session TZ; `is_lossless_order_preserving_cast` returns `false` for `Date`/`Timestamp` ↔
`Timestamptz` due to DST folds and session-dependent midnight.

## 4. Stable `ColumnId`s & Schema Evolution

Columns carry permanent `ColumnId`s indexing an append-only slot list in `TableDef.columns`
([ADR-0020](../adr/0020-stable-column-ids-and-schema-evolution.md)):

- **Metadata-only evolution:** Dropped columns retain their slot with a drop marker in
  `TableDef::evolution`; runs and columnar blocks record their slot count (`schema_columns`).
  Readers synthesize missing trailing slots from the column's default and drop dead slots to `Null`;
  compaction strips dropped column data once the drop is durable below the visibility horizon.
  `MutationOp::Patch` WAL records log only changed slots.
- **Constraints, rewrites & transactional DDL:** `ALTER TABLE` edits defaults, constraints, and
  column renames/adds/drops inside `StagedCatalog` atomically with interleaved DML
  ([ADR-0060](../adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)). `ALTER COLUMN TYPE`,
  `SET`/`DROP NOT NULL`, `ADD`/`DROP PRIMARY KEY`, and backfilled `ADD COLUMN` stream rows through
  a `MemoryGuard`-bounded `RowSpillBuffer` (`Txn::rewrite_table_streaming`) with per-row
  cooperative cancellation while preserving immutable `ColumnId`s. Nullable or default-less
  `ADD COLUMN` checks table emptiness in `O(1)` without scanning or materializing rows:
  `ADD COLUMN ... NOT NULL` without a default succeeds on empty tables (FCW-validated against
  concurrent inserts) and fails with `Error::NullViolation` (`23502`) otherwise.
- **Concurrent write conflict & dependency checks:** A read-write transaction whose snapshot predates
  `ADD COLUMN` or `DROP COLUMN` on a table it puts rows into fails at commit with
  `Error::SchemaChanged` (renames and deletes do not trip it). Primary-key columns cannot be dropped.
  Persisted ID-based `(TableId, ColumnId)` dependency edges for views (`ViewDep`), sequences
  (`SequenceDef::id` / `owned_by_id`), `CHECK` constraints and `DEFAULT` expressions (compiled to
  OID- and `ColumnId`-bound `CatalogExpr` IR in [`catalog_expr_bind.rs`](../../crates/rizzdb-sql/src/catalog_expr_bind.rs)),
  and partial/expression indexes (`IndexDef::referenced_columns()` / `collect_enum_ids()`) enforce
  `RESTRICT` (`2BP01`) or `CASCADE` on `DROP`/`ALTER` and survive `ALTER TYPE`/`ALTER TABLE`
  renames without re-parsing SQL text.

## 5. Frontend Query Limits & Recursion Safety

All syntactic and structural bounds live in one enum table `rizzdb_sql::Limit`
([`crates/rizzdb-sql/src/limits.rs`](../../crates/rizzdb-sql/src/limits.rs)), checked solely through `Limit::check` / `Limit::check_at`
(uniform wording `"{subject} exceeds maximum {what} ({max}{unit})"`). Production code outside
[`limits.rs`](../../crates/rizzdb-sql/src/limits.rs) is forbidden by `cargo xtask check-disallowed` from naming `MAX_*` constants directly
([ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)):

| `Limit` Variant | Max | Bounded Construct |
| --- | --- | --- |
| `Tokens` | `524_288` | Lexical tokens per statement (tightened under active query memory pool; `TokenLimitExceeded`). |
| `IdentBytes` | `256` | Bytes per identifier (quoted or unquoted). |
| `ParamIndex` | `32_767` | Highest `$n` positional parameter. |
| `ExprDepth` | `64` | Parenthesized / recursive expression & subquery nesting (`MAX_BIND_DEPTH = 128` for view expansion). |
| `TreeDepth` | `257` | Total expression tree height (left-deep chains + nesting), also enforced across post-frontend rewrites ([ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)). |
| `ArithChain` | `256` | Unparenthesized `+ -` or `* /` chain length. |
| `AstNodes` | `131_072` | Expression nodes per statement (~20k `IN`/`OR` items; `MAX_BOUND_NODES = 262_144` during view expansion). |
| `Columns` / `TableConstraints` | `1_600` | Columns per table/scope/projection/key/`RETURNING` or constraints per `CREATE TABLE`. |
| `Ctes` / `Joins` / `Windows` | `64` | `WITH` definitions, joins per `FROM`, or named `WINDOW` clauses per `SELECT`. |

**Stack-safety invariants:**
- `rizzdb_core::DepthBudget` (`Copy`) threads explicit recursion budgets through JSON parsing and
  shredding, core `Expr` binding, SQL parsing (`Parser::with_depth`), binding
  (`SqlBinder::with_depth`, `resolve_named_window`), row evaluation, and vectorized compilation.
  `cargo xtask check-disallowed` ([`recursion_rules.rs`](../../tools/xtask/src/lint/recursion_rules.rs)) verifies every recursive cycle in
  AST/JSON/SQL/eval modules carries a `DepthBudget` check or `// recursion-bounded:` marker.
- `SqlExpr`, `Expr`, `BoundExpr`, `TypedExpr`, and `CompiledExpr` implement iterative heap-stack
  `Drop`, and tree predicates (`contains_agg`, `contains_srf`, `contains_window`, `may_error`,
  `conjuncts`) use explicit heap stacks. `combine_conjuncts` builds balanced trees.

## 6. Unified `SqlBinder`, `BindScope`, `SlotId` IR & 3-Tier `TypeCoercer`

The parser AST is `pub(crate)` inside `rizzdb-sql` — no downstream crate can name `SqlExpr`,
`SelectItem`, or `OrderTarget`, so AST column-name resolution is confined by the compiler to
`rizzdb-sql` ([ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md),
[ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)). `parse(sql) -> Parsed`
exposes only `kind() -> StatementKind`, `returns_rows()`, `param_count()`, `explained()`,
`is_locking_select()`, `utility()`, `estimated_bytes()`, and `literals_as_params()`.

- **Integer `SlotId` IR ([`rizzdb-sql/src/ir/`](../../crates/rizzdb-sql/src/ir/)):** `bound::bind` / `SqlBinder::bind_select` resolves every column reference
  to `ColumnBinding { scope: ScopeId, slot: SlotId, depth: u16, data_type }` (`depth == 0` local;
  `depth > 0` enclosing outer scope, collected in `BoundSelect::outer_refs`) and produces
  `BoundStatement` (`Query`, `Insert`, `Update`, `Delete`, `Other`). Every `TypedExpr` carries
  `ExprType::{Known(DataType), Null, Unknown}`. When parameters are present, `bind` binds twice so
  parameter types inferred at a later occurrence propagate everywhere; `check_final_types` rejects
  any remaining indeterminate type (unconstrained `$n` or bare `NULL` defaults to `Text`).
- **One `FROM`-clause namespace (`BindScope`):** `BindScope` ([`ir/scope.rs`](../../crates/rizzdb-sql/src/ir/scope.rs)) is the sole authority
  for `FROM` scoping: `push_item`, `push_join` (returning `NATURAL` common `(left, right)` pairs,
  shadowing the right side, rejecting left-side ambiguity or incompatible pair types), `close_join`
  (hiding the right side of `SEMI`/`ANTI` after `ON`), `star`/`qualified_star`, `resolve_local`, and
  `TableRef::qualifier`. Statement `Describe` ([`describe.rs`](../../crates/rizzdb-sql/src/describe.rs)) binds through `SqlBinder` +
  `TypeCoercer` and returns `BoundSelect::output_schema`, guaranteeing identical column names and
  types across `Describe`, `EXPLAIN`, and execution.
- **DML binding (`RowBinder`, [`row_bind.rs`](../../crates/rizzdb-sql/src/row_bind.rs), [`bound/dml.rs`](../../crates/rizzdb-sql/src/bound/dml.rs)):** Binds `DEFAULT`, `VALUES`, `CHECK`,
  `UPDATE SET`, `ON CONFLICT` (with `EXCLUDED` as a `NATURAL` right side reachable only qualified), and
  `RETURNING` once against the target table's live columns (`SqlBinder::bind_expr_lent` avoids scope
  copies). `INSERT ... SELECT` and `UPDATE ... SET (c1, c2, ...) = (SELECT ...)` share one target-column
  query pipeline (`bind_query_for_target_columns` + `coerce_bound_query_to_target_columns`) that hints
  `$n` parameters across all `UNION`/`VALUES` arms before defaulting to `Text`, coerces all-branch
  untyped string/`NULL` literals uniformly, and enforces `CoercionContext::Assignment` against the
  unified `output_schema` across every branch.
- **Bound aggregate plan (`AggregatePlan` / `PlanAgg`, [`grouping.rs`](../../crates/rizzdb-sql/src/grouping.rs)):** Applies `GROUP BY` /
  `HAVING` output-alias rules, rejects ungrouped column reads outside aggregates, deduplicates
  aggregate calls (with optional boolean `FILTER (WHERE ...)` and intra-aggregate `ORDER BY`), and
  rewrites `SELECT`/`HAVING`/`ORDER BY` expressions onto depth-0 slots `[groups..., aggs...]`.
- **3-tier `TypeCoercer` & canonical semantics ([`coercion.rs`](../../crates/rizzdb-sql/src/coercion.rs), [`rizzdb-core/src/semantics.rs`](../../crates/rizzdb-core/src/semantics.rs)):**
  Implements PostgreSQL's `CoercionContext::{Implicit, Assignment, Explicit}`, `BinaryTypeCoercer`,
  `select_common_type_opt`, single-authority `lookup_scalar_cast` (`CastDescriptor` / `ScalarCastPath`),
  `CastTarget`/`CastRegistry`, and `SqlSetKey` (`sql_set_eq`/`sql_set_hash`).
  - Both static `DataType::can_coerce` / `DataType::can_cast_to` (recursing structurally on
    `CastTarget` without stripping `ColumnTypeBound` on arrays) and runtime `CastRegistry` derive
    from `lookup_scalar_cast`. Unsupported explicit casts fail with `QueryErrorKind::CannotCoerce`
    (`42846`) and SQL type names (even on empty tables/arrays); invalid JSON scalar kinds at runtime
    fail with `Error::InvalidParameterValue` (`22023`).
  - Untyped `'...'` (`unknown`) literals parse at bind time via `DataType::parse_untyped_cmp_literal`
    (preserving natural `Decimal` scale without rounding; failing at bind time with `22P02`/`22003`
    even in short-circuited branches; deferred to runtime `Cast` for `TIMESTAMPTZ`).
  - Typed `TEXT` never implicitly or assignment-coerces to `UUID`, `ARRAY`, numeric, or temporal
    types (`Error::TypeMismatch`, `42804`). `||` with any array operand lowers to
    `ARRAY_CAT`/`ARRAY_APPEND`/`ARRAY_PREPEND`.
  - `CASE`, `COALESCE`, `GREATEST`, `LEAST`, `NULLIF`, and `UNION`/`INTERSECT`/`EXCEPT` unify
    branch/arm types (rejecting incompatible typed branches at bind time, inserting explicit
    `TypedExpr::Cast` nodes for mixed-scale decimals and numeric widening). `TypeCoercer` never
    inserts lossy `Int64 -> Float64` casts inside `Cmp`.

## 7. SQL Feature Semantics

- **Persisted views:** Stored as `ViewDef { name, sql, columns }` in WAL/checkpoint `CatalogHistory`
  with `SELECT *`/`t.*` expanded at `CREATE VIEW` time and ID-based `ViewDep` edges. `SqlBinder`
  expands views into `BoundFrom::Subquery` inside an isolated lexical scope (blocking caller CTEs
  and outer correlated columns), with cycle detection, nesting cap `16`, total expansion cap
  `MAX_VIEW_EXPANSIONS = 64`, and node cap `MAX_BOUND_NODES = 262_144`. `CREATE OR REPLACE VIEW`
  requires existing prefix columns to preserve names and types; `DROP VIEW` enforces `RESTRICT` /
  `CASCADE`.
- **Set operations & recursive CTEs:** `parse_select_inner` folds `UNION`, `EXCEPT`, and `INTERSECT`
  iteratively (`INTERSECT` binds tighter than `UNION`/`EXCEPT`) and wraps parenthesized branches
  with branch-local `ORDER BY`/`LIMIT`/`OFFSET` as derived subqueries. `WITH RECURSIVE` splits
  self-referencing CTEs into anchor and recursive terms for semi-naive fixpoint execution.
- **Window functions & aggregate extensions:** `SqlExpr::Window(Box<SqlWindowCall>)` and named
  `WINDOW` clauses (with inheritance and cycle checks) bind `ROW_NUMBER`, `RANK`, `DENSE_RANK`,
  `PERCENT_RANK`, `CUME_DIST`, `NTILE`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`,
  and windowed aggregates (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`), rejecting invalid placement in
  `WHERE`/`GROUP BY`/`HAVING`/`ON` or nested calls, and validating `ROWS`/`RANGE`/`GROUPS` frame
  bounds (including native `INTERVAL` offsets). Aggregates support `FILTER (WHERE ...)`,
  intra-aggregate `ORDER BY`, `BOOL_AND`/`EVERY`, `BOOL_OR`, `ARRAY_AGG [DISTINCT]`, and
  `STRING_AGG [DISTINCT]`.
- **Set-returning functions (SRFs):** `UNNEST`, `GENERATE_SUBSCRIPTS`, and `GENERATE_SERIES` execute
  in `FROM` (`WITH ORDINALITY`) or in `SELECT` target lists (PostgreSQL lockstep zip via
  `ProjectSet`, padding shorter SRFs with `NULL` and emitting zero rows when all SRFs are empty).
- **`COPY ... TO STDOUT`:** Streams `CopyOutResponse` (`'H'`), 64 KiB `CopyData` (`'d'`) chunks via
  `BoundedAlloc`-metered `TrackedBuf` ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)),
  and `CopyDone` (`'c'`) over `PreparedSql::stream_query` for tables or `COPY (SELECT ...)` in text
  and CSV formats (`HEADER`, `DELIMITER`, `NULL`, `QUOTE`, `ESCAPE`, `FORCE_QUOTE`, `ENCODING`).
- **Persistent schemas & sequences:** Catalog object identity uses structured
  `ObjectName { schema, name }` (`rizzdb-core`, default schema `"public"`, exact-case comparison,
  never split on `.`) paired with `ParsedObjectName { schema: Option<String>, name }` in SQL AST
  and `CatalogLookup` resolution across session `search_path`, so quoted dotted identifiers
  (`public."a.b"` vs. `"a"."b"`, `"a.b"."c.d"`) and mixed-case names never collide; index names are
  stored bare in `IndexDef::name` and scoped by parent table schema. `SequenceDef` persists
  `owned_by_id: Option<(TableId, ColumnId)>` and
  `identity: Option<IdentityKind>` (`Always` enforcing `428C9` vs. `ByDefault`). Committed
  `nextval`/`setval` append non-transactional `AlterSequence { value_only: true }` records via
  `EngineInner::mutate_sequence_durable` so advances survive `ROLLBACK` and crashes without causing
  DDL FCW conflicts; per-session `currval`/`lastval` live in `SessionSeqState` (keyed by
  `ObjectName`, cleared by `DISCARD SEQUENCES`/`ALL`).

## 8. `SqlSession` State Machine & 4-State `GucStack`

Both `rizzdb-server` (`SessionState`) and embedded `rizzdb::Connection` delegate transaction
lifecycle, GUCs, savepoints, sequence state, and row-lock retries to one `rizzdb_query::SqlSession`
([`crates/rizzdb-query/src/session/`](../../crates/rizzdb-query/src/session/)):

- **Lifecycle & ownership:** Holds `Weak<Engine>` (idle sessions never pin `Database::close`),
  `Option<OwnedTxn>`, `TxnBlockState::{Idle, Implicit, Explicit, Aborted}`, a savepoint stack
  (`MAX_SAVEPOINTS_PER_TXN = 256`, `MAX_SAVEPOINT_NAME_BYTES = 256`), `SessionGucs`, and
  `SessionSeqState`. Multi-statement Simple Query and Extended Query pipelines open `Implicit`
  transactions; `StmtSavepointGuard` provides RAII statement rollback inside explicit transactions.
- **Fresh-snapshot lock-wait retries ([ADR-0082](../adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)):**
  Retry eligibility is derived strictly from engine state via `Txn::can_retry_fresh_snapshot()`
  (`!snapshot_used && !has_changes && savepoints.is_empty() && !has_row_locks`), sampled *before*
  statement execution (up to `MAX_LOCK_WAIT_RETRIES = 64`, preserving the original wall-clock
  deadline). `Parsed::is_locking_select()` recursively detects `FOR UPDATE/SHARE` across CTEs,
  subqueries, unions, and `EXPLAIN ANALYZE`. `COPY` validates schema stability via table-scoped
  `Catalog::table_schema_unchanged_since` so unrelated DDL never spuriously aborts with `40001`.
- **4-state transactional `GucStack` ([`session/gucs.rs`](../../crates/rizzdb-query/src/session/gucs.rs)):** Models PostgreSQL's `GucStackState::{Save,
  Local, Set, SetLocal}` per GUC across `GucAction::{Set, Local, Save}` (`SET`, `SET LOCAL`,
  `RESET`, savepoint rollback, and `COMMIT`/`ROLLBACK` transitions) for 13 tracked parameters
  (`application_name`, `client_encoding`, `DateStyle`, `IntervalStyle`, `TimeZone`, `search_path`,
  `extra_float_digits`, `client_min_messages`, `bytea_output`, `default_transaction_read_only`,
  `transaction_read_only`, `lock_timeout`, `statement_timeout`; `MAX_GUC_VALUE_BYTES = 4096`).
  Changes to reportable parameters emit `ParameterStatus` frames on `pgwire`. Unsupported `SET`
  parameters outside the pooler allowlist fail with `0A000` ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)).

## 9. Virtual `pg_catalog` & `information_schema`

System introspection views are synthesized on demand from the active MVCC catalog snapshot with
zero persisted shadow tables ([`crates/rizzdb-query/src/sql/pg_catalog/`](../../crates/rizzdb-query/src/sql/pg_catalog/)):

- **Snapshot-derived `Storage` overlay:** `CatalogReader` / `CatalogStorage` maps `pg_catalog.*`,
  unqualified `pg_*` views, and `information_schema.*` to reserved `TableId`s starting at
  `CATALOG_TABLE_ID_BASE = 0xFFFF_0000` (disjoint from user tables and `VirtualReader` IDs) and
  exposes them as ordinary `Storage` scan sources to `rizzdb-exec` (joins, filters, CTEs,
  subqueries, and `Describe` work identically; writes fail as unknown mutable tables).
- **Disjoint 64-bit tagged synthetic OIDs:** Built-in namespaces use standard PostgreSQL OIDs (`11`
  `pg_catalog`, `2200` `public`, `13100` `information_schema`); built-in scalar/array types use PG
  OIDs from `DataType::pg_oid`; user enums occupy `ENUM_OID_BASE = 200_000..`; dynamic catalog
  objects use disjoint 64-bit high-bit tags (`1 << 48` table, `2 << 48` view, `3 << 48` index,
  `4 << 48` PK constraint, `5 << 48` unique, `6 << 48` check, `7 << 48` FK, `8 << 48` attrdef,
  `9 << 48` sequence, `10 << 48` user namespace).
- **Reflection fidelity:** Surfaces real catalog `IndexDef`s for `<table_name>_pkey`
  ([ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md)), persisted views
  (`relkind = 'v'`, `pg_views`), native typed arrays (`pg_index.indkey`/`indclass` as 0-based
  arrays, `pg_constraint.conkey`/`confkey`, `pg_class.reloptions`), user schemas (`pg_namespace`),
  sequences & identity columns (`pg_sequences`, `attidentity`), enums (`pg_enum`, `pg_type` with
  `typtype = 'e'`, `udt_name`), expression/partial indexes (`indkey = 0`, deparsed `indexprs`/
  `indpred`, excluded from `pg_constraint`), and persisted comments (`pg_description`,
  `obj_description`/`col_description`/`shobj_description`). Catalog helper functions (`format_type`,
  `pg_get_indexdef`, `pg_get_constraintdef`, `pg_get_expr`, `to_regclass`) read an explicit
  `CatalogFnSnapshot` installed via `QueryCtx::with_catalog_funcs` (allocated only when
  `Prepared::calls_catalog()` is true) and quote definitions via canonical identifier quoters.
