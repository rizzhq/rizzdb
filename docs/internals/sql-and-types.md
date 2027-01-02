# SQL Frontend, Type System & Session State

## At a Glance

RizzDB separates SQL handling into **three strict layers** so PostgreSQL ecosystem compatibility
(`pgwire`, ORMs, `pg_catalog`) never leaks wire or catalog assumptions down into storage or MVCC.

SQL text enters `rizzdb-sql` through a single lexer and parser whose AST is **`pub(crate)`** — no
downstream crate can read raw column names or AST nodes. `SqlBinder` + `BindScope` + `TypeCoercer`
compile every statement into an integer **`SlotId` IR** (`BoundStatement` / `TypedExpr`) before
`rizzdb-exec` ever sees it. On top, `SqlSession` manages transactions, savepoints, 4-state
transactional GUCs, sequence state, and on-demand virtual `pg_catalog` / `information_schema` views.

```mermaid
flowchart LR
    sql["SQL Text"] --> lex["Lexer & Parser\n(pub(crate) AST,\nLimit + DepthBudget)"]
    lex --> bind["SqlBinder + BindScope\n(CatalogLookup,\n2-pass param inference)"]
    bind --> coerce["3-Tier TypeCoercer\n(Implicit / Assignment /\nExplicit CastRegistry)"]
    coerce --> ir["SlotId IR\n(BoundStatement /\nTypedExpr)"]
    ir --> exec["rizzdb-exec\n(Plan & Execute)"]
    ir --> desc["Describe\n(BoundSelect::output_schema)"]
```

### Core Invariants

1. **AST never escapes `rizzdb-sql`:** Downstream crates consume only finalized `BoundStatement` /
   `TypedExpr` with integer `SlotId`s; `Describe`, `EXPLAIN`, and execution share the exact same
   bound `output_schema`.
2. **Single type-dispatch & single cast authority:** All logical-to-physical type dispatch lives in
   `rizzdb_core::types`, and both static (`can_cast_to`) and runtime (`CastRegistry`) casts derive
   from `lookup_scalar_cast`.
3. **One `Limit` table & explicit `DepthBudget`:** Production code outside
   [`limits.rs`](../../crates/rizzdb-sql/src/limits.rs) never names `MAX_*` constants directly;
   every recursive AST/JSON/SQL/eval cycle checks `DepthBudget` (enforced by `xtask`).
4. **Catalog-free, deterministic core:** `TimeZone` parses embedded `jiff-tzdb` in `#![no_std]` with
   zero host I/O; `ENUM` ordering uses gap-spaced `i64` sort orders (`1 << 40`) so storage and
   indexes need no catalog lookups.
5. **Snapshot-derived virtual `pg_catalog`:** System views synthesize on demand from the active MVCC
   snapshot under reserved `TableId`s (`0xFFFF_0000+`) — zero persisted shadow tables.

### Code Map

| Crate | Layer Role | Key Entry Points |
| --- | --- | --- |
| `rizzdb-core` | Logical/physical types, `Value` (24 B), `ArrayVal`, `TimeZone`, `DepthBudget`, `CatalogExpr` | [`value.rs`](../../crates/rizzdb-core/src/value.rs), [`array.rs`](../../crates/rizzdb-core/src/array.rs), [`array_val.rs`](../../crates/rizzdb-core/src/array_val.rs), [`timezone.rs`](../../crates/rizzdb-core/src/types/timezone.rs), [`semantics.rs`](../../crates/rizzdb-core/src/semantics.rs) |
| `rizzdb-sql` | Lexer, parser, `Limit`, `SqlBinder`, `BindScope`, `SlotId` IR, `TypeCoercer`, `Describe` | [`lexer.rs`](../../crates/rizzdb-sql/src/lexer.rs), [`limits.rs`](../../crates/rizzdb-sql/src/limits.rs), [`ir/`](../../crates/rizzdb-sql/src/ir/), [`coercion.rs`](../../crates/rizzdb-sql/src/coercion.rs), [`describe.rs`](../../crates/rizzdb-sql/src/describe.rs) |
| `rizzdb-query` | `SqlSession`, 4-state `GucStack`, savepoints, `COPY`, virtual `pg_catalog` | [`session/`](../../crates/rizzdb-query/src/session/), [`session/gucs.rs`](../../crates/rizzdb-query/src/session/gucs.rs), [`sql/pg_catalog/`](../../crates/rizzdb-query/src/sql/pg_catalog/) |

*Related specs:* [query-execution.md](query-execution.md) ·
[server-and-security.md](server-and-security.md) ·
[mvcc-and-transactions.md](mvcc-and-transactions.md)

---

## 1. Layered SQL Dialect & PostgreSQL Compatibility Boundary

RizzDB enforces a three-layer separation
([ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md)):

| Layer | Crates | Responsibility |
| --- | --- | --- |
| **Layer 0 — Engine core** | `rizzdb-wire`, `rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-store`, `rizzdb-index`, `rizzdb-seg`, `rizzdb-txn` | PostgreSQL-agnostic MVCC, LSM/column storage, and derived indexes. No PG OIDs (except pure formatting helpers on `DataType`), catalog views, or wire framing. |
| **Layer 1 — RizzDB SQL** | `rizzdb-sql`, `rizzdb-funcs`, `rizzdb-exec` | One coherent SQL dialect rooted in standard SQL + PG conventions (`$1`, `::`, `->`/`->>`, `ILIKE`, `ON CONFLICT`, `RETURNING`, `COPY`) plus non-conflicting HTAP/Search extensions (`WITH (storage = 'column')`, `USING BITMAP (... BANDS ...)`, `USING FULLTEXT`, `fts_match()`, `bm25()`). |
| **Layer 2 — PG adapter** | `rizzdb-query`, `rizzdb-server` | Default `pgwire` v3.0 protocol, virtual `pg_catalog`/`information_schema`, PG catalog helper functions (`format_type`, `pg_get_indexdef`, `to_regtype`, `::regclass`), and session GUC/pooler handling. |

- **Lexical rules ([`rizzdb-sql/src/lexer.rs`](../../crates/rizzdb-sql/src/lexer.rs)):** Unquoted
  identifiers fold to ASCII lowercase (`parse_ident`); double-quoted identifiers preserve exact case
  and reject `""`; all catalog/column/alias/CTE/index lookups compare with exact (`==`) matching.
  Supports PG 16+ radix literals (`0x`/`0o`/`0b`), `_` digit separators, trailing-junk rejection,
  `E'...'`/`e'...'` escapes, and scientific notation (exact `Decimal` when representable, else
  `Float64`).
- **Explicit non-goals (rejected with `0A000` / schema errors):** physical `ctid`/`VACUUM`,
  `PL/pgSQL` procedures/triggers, C `.so` extensions, and `SERIALIZABLE` SSI (engine provides
  Snapshot Isolation + FCW + `SELECT ... FOR UPDATE/SHARE`; see
  [mvcc-and-transactions.md](mvcc-and-transactions.md)).

<details>
<summary>Intentional dialect contracts (floats, Decimal scale, strings & JSON)</summary>

- **Floats & mixed numeric comparisons:** `-0.0` canonicalizes to `+0.0` and all NaNs to one
  positive NaN; ordering/equality use `f32::total_cmp`/`f64::total_cmp` (`NaN = NaN`,
  `NaN > +Infinity`). Mixed `Int64` vs. `Float64` comparisons use exact `sql_cmp_mixed` above
  $2^{53}$.
- **`Decimal` scale & aggregates:** Every `Decimal` carries its static type's exact scale: `/` uses
  `max(s1, s2, 16)` places; `AVG(Decimal(p, s))` uses `Decimal(38, min(max(s, 16), 38 - (p - s)))`;
  bare `::numeric` preserves decimal types, gives integers `Decimal(38, 0)`, and gives
  text/float/JSON/params `Decimal(38, 16)`. `SUM(int2|int4|int8)` accumulates in `i128` and returns
  `int8` (`22003` overflow); `SUM(float4)` returns `float4`; `AVG(int*|float*)` returns `float8`.
- **Strings, JSON & DML bounds:** `CHAR(n)` pads on write and compares/measures as `Text` (`OID 25`,
  not blank-ignoring `bpchar`); `VARCHAR(n)` enforces bounds while reporting `OID 25`; string order
  is C-locale UTF-8 byte order; `JSON`/`JSONB` share one canonical representation supporting `=`;
  `LIMIT` requires an integer; DML rejects lossy float/decimal-to-int and int-to-text assignments
  without explicit casts.

</details>

---

## 2. Type System & Single Type-Dispatch Point

`rizzdb-core` separates logical SQL types (`DataType: Copy`), physical storage/kernel types
(`PhysicalType`), and parameterless kinds (`TypeKind`), with `size_of::<Value>() == 24` asserted at
compile time ([`crates/rizzdb-core/src/value.rs`](../../crates/rizzdb-core/src/value.rs)). All
type-specific dispatch lives solely in `rizzdb_core::types` (`DataType::physical()`,
`admits(&Value)`, `decimal(p, s)`, `Value::physical()`, `from_physical`, capability predicates
`is_key_type`/`is_index_type`/`is_bandable`/`is_ordered_index_type`/`is_orderable`, aggregate
finishers `sum_type`/`avg_type`/`sum_finish`/`avg_finish`, and
`pg_oid`/`pg_type_name`/`from_pg_oid`). `Value` intentionally has no `data_type()` method; `xtask`
enforces wildcard-free `value_bytes` and `columns_bytes` estimators
([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).

| Logical `DataType` | `PhysicalType` | PG OID (Array) | WAL Type / Value Tag | Ordering & Key Notes |
| --- | --- | --- | --- | --- |
| `Int16` / `Int32` / `Int64` | `I16` / `I32` / `I64` | `21`/`23`/`20` (`1005`/`1007`/`1016`) | `9`/`10`/base · `14`/`15`/base | 2/4/8 B sign-flipped BE keys; width-preserving math (`22003` overflow) |
| `Float32` / `Float64` | `F32` / `F64` | `700`/`701` (`1021`/`1022`) | `11`/base · `16`/base | Canonical `+0.0`/NaN; `total_cmp`; accepts `'NaN'`/`'Infinity'`/`'-Infinity'`, `round_ties_even` |
| `Bool` | `Bool` | `16` (`1000`) | base | 3VL predicates (`WHERE`/`HAVING`/`ON` require `Bool` or `NULL`) |
| `Decimal { precision, scale }` | `I64` (`p ≤ 18`), `I128` (`19..=38`) | `1700` (`1231`) | base + `p,s` · `6` (`i64`) / `10` (`i128`) | `MAX_NARROW_DECIMAL_PRECISION = 18`; 8 B/16 B sign-flipped BE; 128/256-bit math; assignment rounds half-away-from-zero |
| `Date` | `I64` | `1082` (`1182`) | base · `7` (`i32` days) | Proleptic Gregorian `0001-01-01`..`9999-12-31` (Hinnant, days since 1970-01-01) |
| `Timestamp` | `I64` | `1114` (`1115`) | base · `8` (`i64` µs) | Microseconds since `1970-01-01T00:00:00` without TZ; space separator in text output |
| `Timestamptz` | `I64` | `1184` (`1185`) | `14` · `18` (`i64` UTC µs) | Distinct `Value::Timestamptz(TimestampMicros)`; session-TZ text I/O; PG 2000-01-01 binary epoch |
| `Time` | `I64` | `1083` (`1183`) | `16` · `21` (`i64` µs) | `TimeMicros` in `0..=86_400_000_000` (`00:00:00`..`24:00:00`); full PK/bitmap/ordered support |
| `Interval` | `Interval` | `1186` (`1187`) | `15` · `22` (16 B LE) | `{ micros: i64, days: i32, months: i32 }`; ordered/hashed by `span_micros: i128` (`1 mo = 30 d`); `is_ordered_index_type = true`, `is_key_type = false` |
| `Uuid` | `I128` | `2950` (`2951`) | `13` · `17` (16 B) | `Value::Uuid([u8; 16])`; bijection `(u128::from_be_bytes(b) ^ (1<<127)) as i128`; `gen_random_uuid()` via `Resources::random_u64` |
| `Text` / `Bytes` | `Text` / `Bytes` | `25`/`17` (`1009`/`1001`) | base / blob `11`,`13` | C-locale UTF-8 / raw bytes; out-of-row `.blb` above threshold ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)) |
| `Json` (`JSON`/`JSONB`) | `Json` | `114` (`199`) | base / blob `12` | Pure-Rust streaming normalizer + `TrackedVec`-backed `JsonTape` ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)); sorted keys, last key wins |
| `Enum(EnumTypeId)` | `I64` | `200_000 + 2*id` (`+1`) | `17 + u32` · `23 + u32 + i64` | `EnumVal { type_id, sort_order }`; `ENUM_SORT_STEP = 1 << 40`; catalog-free storage ordering |
| `Array(ArrayElemType)` | `Array` | per-elem (`1000..`) | `12 + elem` · `19` / blob `20` | Binary `ArrayVal(Arc<[u8]>)`; up to 6 rectangular dims; `Array(Json)` non-orderable |

<details>
<summary>Interval/Time arithmetic, binary ArrayVal layout & ENUM lifecycle details</summary>

- **`Interval` & `Time` arithmetic:** `date ± interval` promotes to midnight `Timestamp`;
  `timestamp`/`timestamptz ± interval` add calendar months (end-of-month clamped), days, and µs
  (DST-aware wall-clock for `timestamptz`); `timestamp - timestamp` applies `justify_hours`;
  `time ± interval` wraps mod 24 h; `interval *|/` numeric cascades fractional months (`30 d`) and
  days (`86400 s`) down only; `date_bin(stride, source, origin)` rejects `stride.months != 0`
  (`0A000`) and `stride <= 0` (`22008`), flooring toward `-infinity`. Columnar chunks use
  `Encoding::Interval = 15` with `ZoneValue::Int128(span_micros)`.
- **Binary `ArrayVal` ([`array.rs`](../../crates/rizzdb-core/src/array.rs),
  [`array_val.rs`](../../crates/rizzdb-core/src/array_val.rs),
  [`key.rs`](../../crates/rizzdb-core/src/key.rs)):** Layout:
  `[elem_tag: u8, ndim: u8, flags: u8 (bit 0 = has_nulls), reserved: u8 = 0]`, followed for
  `TAG_ENUM = 17` by 4 B LE `EnumTypeId`, then `ndim` LE `u32` dims, `ndim` LE `i32` lower bounds,
  optional `ceil(nitems / 8)` LSB-first validity bitmap, and row-major non-null payloads (`1+16` B
  `(scale, i128)` `Decimal`, 8 B `Enum`/`Time`, 16 B `Interval`, `u32 len + bytes` variable types).
  Out-of-row `.blb` uses `BlobKind::Array = 4` (`TAG_BLOB_ARRAY = 20`). Every constructor/decoder
  enforces `dim > 0 && lb.checked_add(dim).is_some()` (matching `ArrayVal::dim_upper` and PG
  `ArrayCheckBoundsSafe`), and text array parsing polls cancel every `CANCEL_SCAN_STRIDE` chars.
  Comparison matches PG `array_cmp` (`ArrayVal::cmp_mixed_in_tz`, inner `NULL` **LAST**, mixed-scale
  `NUMERIC[]` via `Decimal::cmp_mixed`/`canonical_key()`, then `nitems`, `ndim`, `dims`, `lbounds`;
  `Array(Timestamptz)` isolated from `Array(Date|Timestamp)` `42883`).
  [`key.rs`](../../crates/rizzdb-core/src/key.rs) encodes non-JSON arrays prefix-freely (`0x01` +
  elem or `0x02` null, `0x00` terminator, `ndim`, BE `dims`, sign-flipped BE `lbounds`, `!b` for
  `DESC`). `parse_pg_array` strictly requires `{...}` (whitespace parsing is confined to 1D 0-based
  `int2vector` OID `22` / `oidvector` OID `30`).
- **User-defined `ENUM` (`EnumDef`, `EnumTypeId`):** Monotonic IDs from `0`, never recycled
  (`CatalogLifecycle::enum_dropped`). `EnumTypeId::MAX_RAW` (`((i32::MAX - ENUM_OID_BASE - 1) / 2)`)
  bounds raw IDs via `EnumTypeId::try_new` at every untrusted boundary (WAL/catalog codec,
  `ArrayVal::from_bytes`, `DataType::from_pg_oid`, DDL allocation, `ENUM_*` functions), keeping
  `ENUM_OID_BASE = 200_000` scalar (`+ id * 2`) and array (`+ id * 2 + 1`) OIDs bijective inside
  `200_000..=i32::MAX`. Initial labels `0..k` get `(i + 1) * ENUM_SORT_STEP` (`1 << 40`);
  `ALTER TYPE ... ADD VALUE` appends (`+ STEP`), prepends (`- STEP`), or bisects
  `lo + (hi - lo) / 2` (40 bisections/gap; `InvalidValue` if `hi - lo <= 1`). `ADD VALUE` and
  `RENAME VALUE` are $O(1)$ metadata-only. `Resources::enum_def` (`EnumOverlayResources`,
  `SnapshotEvalResources` required by `CompiledTableConstraints` across `COPY FROM STDIN` and
  `Database::bulk_load`, `EnumSnapshot` for portals/`COPY`) threads label lookup into fail-closed
  formatting (`try_format_text_with_enums`, `try_format_pg_text_with_enums`,
  `value_to_json_with_enums`), `CastRegistry::cast_scalar_with_enums`,
  `DataType::bind_param_value_with_ctx`, `TRUNCATE`, and wire codecs (failing with
  `Error::InvalidValue` rather than `"enum(id:ord)"`). Internal deparsing
  (`DataType::write_sql_type_with_enums`, `Value::write_sql_literal_with_enums`, `pg_get_indexdef`,
  `TRUNCATE`) unconditionally qualifies via `EnumDef::qualified_sql_name()`. `DROP TYPE RESTRICT`
  rejects live column (`Array(Enum)` included) or `ViewDep::Enum` refs; `CASCADE` atomically drops
  dependent indexes, `CHECK`s, FKs, columns, and views.

</details>

---

## 3. Session `TimeZone` & Embedded IANA TZDB

`rizzdb-core` implements a `#![no_std]`, zero-`unsafe` RFC 8536 TZif v2/v3 + POSIX TZ parser over
the static `jiff-tzdb` table (zero transitive deps, no host filesystem I/O;
[ADR-0011](../adr/0011-deterministic-io-and-simulation.md),
[ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md),
[ADR-0117](../adr/0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)).

- **Representation ([`timezone.rs`](../../crates/rizzdb-core/src/types/timezone.rs)):** `TimeZone`
  stores `Utc`, `Fixed(i32)` (seconds east of UTC), or `Arc<TzifZone>` (pre-parsed 64-bit
  transitions + local types + POSIX footer), giving $O(1)$ clones and $O(\log T)$ allocation-free
  lookups.
- **Sign & DST rules:** String specs (`SET TIME ZONE 'str'`, `AT TIME ZONE`, 3-arg `date_trunc`)
  resolve case-insensitive IANA zones, PG abbreviations, and POSIX TZ (`+` = west, `-` = east);
  numeric/`INTERVAL` `SET TIME ZONE` and `TIMESTAMPTZ` literal offsets use ISO sign (`+` = east,
  displayed as POSIX `<-05>+05` in `SHOW TimeZone`). Ambiguous fall-back wall times pick standard
  time; spring-forward gaps shift forward by the DST jump.
- **Plan safety:** `Resources::time_zone(&self)` propagates the session zone explicitly
  ([ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)); untyped string
  comparisons against `TIMESTAMPTZ` compile to runtime `Cast` nodes so cached plans honor session
  TZ; `is_lossless_order_preserving_cast` returns `false` for `Date`/`Timestamp` ↔ `Timestamptz`.

---

## 4. Stable `ColumnId`s & Schema Evolution

Columns carry permanent `ColumnId`s indexing an append-only slot list in `TableDef.columns`
([ADR-0020](../adr/0020-stable-column-ids-and-schema-evolution.md)):

- **Metadata-only evolution:** Dropped columns retain their slot with a drop marker in
  `TableDef::evolution`; runs/blocks record `schema_columns`. Readers synthesize trailing defaults
  and drop dead slots to `Null`; compaction strips dropped data below the visibility horizon.
  `MutationOp::Patch` WAL records log only changed slots.
- **Constraints, rewrites & transactional DDL:** `ALTER TABLE` executes inside `StagedCatalog`
  atomically with interleaved DML
  ([ADR-0060](../adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)).
  `ALTER COLUMN TYPE`, `SET`/`DROP NOT NULL`, `ADD`/`DROP PRIMARY KEY`, and backfilled `ADD COLUMN`
  stream rows via `MemoryGuard`-bounded `RowSpillBuffer` (`Txn::rewrite_table_streaming`) with
  per-row cancellation while keeping `ColumnId`s immutable. Nullable/default-less `ADD COLUMN`
  checks emptiness in `O(1)`: `ADD COLUMN ... NOT NULL` without default succeeds on empty tables
  (FCW-validated) and fails with `Error::NullViolation` (`23502`) otherwise.
- **Conflict & dependency edges:** Read-write txns predating `ADD`/`DROP COLUMN` on a table they
  insert/update into fail commit with `Error::SchemaChanged` (renames and deletes do not).
  Primary-key columns cannot be dropped. ID-based `(TableId, ColumnId)` edges for views (`ViewDep`),
  sequences (`SequenceDef::id` / `owned_by_id`), `CHECK`/`DEFAULT` (`CatalogExpr` IR in
  [`catalog_expr_bind.rs`](../../crates/rizzdb-sql/src/catalog_expr_bind.rs)), and
  partial/expression indexes (`IndexDef::referenced_columns()` / `collect_enum_ids()`) enforce
  `RESTRICT` (`2BP01`) / `CASCADE` and survive renames without SQL re-parsing.

---

## 5. Frontend Query Limits & Recursion Safety

All syntactic and structural bounds live in one enum `rizzdb_sql::Limit`
([`crates/rizzdb-sql/src/limits.rs`](../../crates/rizzdb-sql/src/limits.rs)), checked solely via
`Limit::check` / `Limit::check_at` (`xtask` bans naming `MAX_*` outside
[`limits.rs`](../../crates/rizzdb-sql/src/limits.rs);
[ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)):

| `Limit` Variant | Max | Bounded Construct |
| --- | --- | --- |
| `Tokens` | `524_288` | Lexical tokens per statement (tightened under query memory pool; `TokenLimitExceeded`) |
| `IdentBytes` | `256` | Bytes per identifier (quoted or unquoted) |
| `ParamIndex` | `32_767` | Highest `$n` positional parameter |
| `ExprDepth` | `64` | Expression & subquery nesting (`MAX_BIND_DEPTH = 128` for view expansion) |
| `TreeDepth` | `257` | Total expression tree height (also enforced across post-frontend rewrites; [ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)) |
| `ArithChain` | `256` | Unparenthesized `+ -` or `* /` chain length |
| `AstNodes` | `131_072` | Expression nodes per statement (`MAX_BOUND_NODES = 262_144` during view expansion) |
| `Columns` / `TableConstraints` | `1_600` | Columns per table/scope/projection/key/`RETURNING` or constraints per `CREATE TABLE` |
| `Ctes` / `Joins` / `Windows` | `64` | `WITH` definitions, joins per `FROM`, or named `WINDOW` clauses per `SELECT` |

- **Stack safety:** `rizzdb_core::DepthBudget` (`Copy`) threads recursion budgets through JSON
  parsing/shredding, `Expr` binding, `Parser::with_depth`, `SqlBinder::with_depth` /
  `resolve_named_window`, row eval, and vectorized compilation (enforced by
  [`recursion_rules.rs`](../../tools/xtask/src/lint/recursion_rules.rs)). `SqlExpr`, `Expr`,
  `BoundExpr`, `TypedExpr`, and `CompiledExpr` use iterative heap-stack `Drop`; tree predicates
  (`contains_agg`, `contains_srf`, `contains_window`, `may_error`, `conjuncts`) use explicit heap
  stacks; `combine_conjuncts` builds balanced trees.

---

## 6. Unified `SqlBinder`, `BindScope`, `SlotId` IR & 3-Tier `TypeCoercer`

`parse(sql) -> Parsed` exposes only metadata (`kind() -> StatementKind`, `returns_rows()`,
`param_count()`, `explained()`, `is_locking_select()`, `utility()`, `estimated_bytes()`,
`literals_as_params()`), keeping the parser AST strictly `pub(crate)`
([ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md),
[ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)).

- **Integer `SlotId` IR ([`rizzdb-sql/src/ir/`](../../crates/rizzdb-sql/src/ir/)):** `bound::bind` /
  `SqlBinder::bind_select` resolves columns to
  `ColumnBinding { scope: ScopeId, slot: SlotId, depth: u16, data_type }` (`depth == 0` local;
  `depth > 0` outer scope in `BoundSelect::outer_refs`) and outputs `BoundStatement` (`Query`,
  `Insert`, `Update`, `Delete`, `Other`). Every `TypedExpr` carries
  `ExprType::{Known(DataType), Null, Unknown}`. Parameterized queries bind twice to propagate
  inferred parameter types before `check_final_types` (unconstrained `$n` or bare `NULL` defaults to
  `Text`).
- **One `FROM` namespace (`BindScope`, [`ir/scope.rs`](../../crates/rizzdb-sql/src/ir/scope.rs)):**
  Sole authority for `push_item`, `push_join` (`NATURAL` shadowing + ambiguity/type checks),
  `close_join` (hiding right side of `SEMI`/`ANTI` after `ON`), `star`/`qualified_star`,
  `resolve_local`, and `TableRef::qualifier`. `Describe`
  ([`describe.rs`](../../crates/rizzdb-sql/src/describe.rs)) returns `BoundSelect::output_schema`,
  guaranteeing parity with `EXPLAIN` and execution.
- **3-tier `TypeCoercer` ([`coercion.rs`](../../crates/rizzdb-sql/src/coercion.rs),
  [`semantics.rs`](../../crates/rizzdb-core/src/semantics.rs)):** Implements
  `CoercionContext::{Implicit, Assignment, Explicit}`, `BinaryTypeCoercer`,
  `select_common_type_opt`, single-authority `lookup_scalar_cast` (`CastDescriptor` /
  `ScalarCastPath`), `CastTarget`/`CastRegistry`, and `SqlSetKey` (`sql_set_eq`/`sql_set_hash`).

<details>
<summary>DML binding, aggregate planning & coercion edge rules</summary>

- **DML (`RowBinder`, [`row_bind.rs`](../../crates/rizzdb-sql/src/row_bind.rs),
  [`bound/dml.rs`](../../crates/rizzdb-sql/src/bound/dml.rs)):** Binds `DEFAULT`, `VALUES`, `CHECK`,
  `UPDATE SET`, `ON CONFLICT` (`EXCLUDED` as `NATURAL` right side reachable only qualified), and
  `RETURNING` once (`SqlBinder::bind_expr_lent` avoids scope copies). `INSERT ... SELECT` and
  `UPDATE ... SET (c1, c2, ...) = (SELECT ...)` share `bind_query_for_target_columns` +
  `coerce_bound_query_to_target_columns` to hint `$n` across `UNION`/`VALUES` arms, coerce untyped
  literals uniformly, and enforce `CoercionContext::Assignment` against `output_schema`.
- **Aggregates (`AggregatePlan` / `PlanAgg`,
  [`grouping.rs`](../../crates/rizzdb-sql/src/grouping.rs)):** Enforces `GROUP BY`/`HAVING`
  output-alias rules, rejects ungrouped column reads, deduplicates aggregates (with optional
  `FILTER (WHERE ...)` and intra-aggregate `ORDER BY`), and rewrites `SELECT`/`HAVING`/`ORDER BY`
  onto depth-0 slots `[groups..., aggs...]`.
- **Coercion rules:** Both `DataType::can_coerce`/`can_cast_to` (recursing on `CastTarget` without
  stripping `ColumnTypeBound` on arrays) and `CastRegistry` derive from `lookup_scalar_cast`.
  Unsupported casts fail with `QueryErrorKind::CannotCoerce` (`42846`); invalid JSON scalar kinds
  fail with `Error::InvalidParameterValue` (`22023`). Untyped `'...'` literals parse at bind time
  via `DataType::parse_untyped_cmp_literal` (`22P02`/`22003` even in short-circuited branches;
  deferred to runtime `Cast` for `TIMESTAMPTZ`). Typed `TEXT` never implicitly or assignment-coerces
  to `UUID`, `ARRAY`, numeric, or temporal types (`Error::TypeMismatch`, `42804`). `||` with any
  array lowers to `ARRAY_CAT`/`ARRAY_APPEND`/`ARRAY_PREPEND`, and chained array subscripts
  (`arr[i][j]`) preserve the underlying array element type.
  `CASE`/`COALESCE`/`GREATEST`/`LEAST`/`NULLIF`/`UNION`/`INTERSECT`/`EXCEPT` and 3-arg `LAG`/`LEAD`
  `(value, default)` unify branch types with explicit `TypedExpr::Cast` nodes;
  `ROW(e1, ...) op NULL` evaluates all element expressions before returning `NULL`; `TypeCoercer`
  never inserts lossy `Int64 -> Float64` casts inside `Cmp`.

</details>

---

## 7. SQL Feature Semantics

| Feature | Implementation Summary |
| --- | --- |
| **Persisted views & DDL** | `ViewDef { name, sql, columns }` with `SELECT *` expanded at `CREATE VIEW` and ID-based `ViewDep` edges; `SqlBinder` expands into isolated `BoundFrom::Subquery` (depth cap `16`, `MAX_VIEW_EXPANSIONS = 64`, `MAX_BOUND_NODES = 262_144`); `CREATE OR REPLACE` preserves prefix names/types; `DROP VIEW`/`DROP INDEX` enforce `RESTRICT`/`CASCADE` (dropping dependent FKs on `DROP INDEX ... CASCADE`) |
| **Set ops & recursive CTEs** | `parse_select_inner` folds `UNION`/`EXCEPT`/`INTERSECT` iteratively (`INTERSECT` tighter) and wraps parenthesized branches with local `ORDER BY`/`LIMIT`/`OFFSET`; `WITH RECURSIVE` splits anchor + recursive terms for semi-naive fixpoint |
| **Windows & aggregates** | `SqlExpr::Window(Box<SqlWindowCall>)` + named `WINDOW` (inheritance + cycle checks): `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `PERCENT_RANK`, `CUME_DIST`, `NTILE`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`, windowed aggregates, `ROWS`/`RANGE`/`GROUPS` (incl. `INTERVAL` offsets); aggregates support `FILTER`, `ORDER BY`, `BOOL_AND`/`EVERY`, `BOOL_OR`, `ARRAY_AGG [DISTINCT]`, `STRING_AGG [DISTINCT]` |
| **Set-returning functions** | `UNNEST`, `GENERATE_SUBSCRIPTS`, `GENERATE_SERIES` in `FROM` (`WITH ORDINALITY`) or `SELECT` target lists (PG lockstep zip via `ProjectSet`) |
| **`COPY ... TO STDOUT`** | Streams `CopyOutResponse` (`'H'`), 64 KiB `CopyData` (`'d'`) via `BoundedAlloc`-metered `TrackedBuf` ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)), and `CopyDone` (`'c'`) over `PreparedSql::stream_query` (text & CSV options) |
| **Schemas & sequences** | Structured `ObjectName { schema, name }` (default `"public"`, exact-case, never split on `.`) + `ParsedObjectName` across `search_path` (bare schema-scoped `IndexDef::name`). `SequenceDef` persists `owned_by_id` and `identity: Option<IdentityKind>` (`Always` `428C9` vs. `ByDefault`). `nextval`/`setval` append non-transactional `AlterSequence { value_only: true }` via `EngineInner::mutate_sequence_durable`; session `currval`/`lastval` live in `SessionSeqState` (cleared by `DISCARD SEQUENCES`/`ALL`) |

---

## 8. `SqlSession` State Machine & 4-State `GucStack`

Both `rizzdb-server` (`SessionState`) and embedded `rizzdb::Connection` delegate transaction
lifecycle, GUCs, savepoints, sequence state, and lock retries to `rizzdb_query::SqlSession`
([`crates/rizzdb-query/src/session/`](../../crates/rizzdb-query/src/session/)):

- **Lifecycle:** Holds `Weak<Engine>` (idle sessions never pin `Database::close`),
  `Option<OwnedTxn>`, `TxnBlockState::{Idle, Implicit, Explicit, Aborted}`, savepoint stack
  (`MAX_SAVEPOINTS_PER_TXN = 256`, `MAX_SAVEPOINT_NAME_BYTES = 256`), `SessionGucs`, and
  `SessionSeqState`. Multi-statement Simple Query and Extended Query pipelines open `Implicit` txns;
  `StmtSavepointGuard` handles RAII statement rollback inside explicit txns.
- **Lock-wait retries ([ADR-0082](../adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)):**
  Eligibility derives strictly from `Txn::can_retry_fresh_snapshot()`
  (`!snapshot_used && !has_changes && savepoints.is_empty() && !has_row_locks`), sampled before
  execution (up to `MAX_LOCK_WAIT_RETRIES = 64`, preserving original deadline).
  `Parsed::is_locking_select()` recursively detects `FOR UPDATE/SHARE` across CTEs, subqueries,
  unions, and `EXPLAIN ANALYZE`. `COPY` validates schema stability via
  `Catalog::table_schema_unchanged_since`.
- **4-state `GucStack` ([`session/gucs.rs`](../../crates/rizzdb-query/src/session/gucs.rs)):**
  Models `GucStackState::{Save, Local, Set, SetLocal}` across `GucAction::{Set, Local, Save}` for 13
  parameters (`application_name`, `client_encoding`, `DateStyle`, `IntervalStyle`, `TimeZone`,
  `search_path`, `extra_float_digits`, `client_min_messages`, `bytea_output`,
  `default_transaction_read_only`, `transaction_read_only`, `lock_timeout`, `statement_timeout`;
  `MAX_GUC_VALUE_BYTES = 4096`). Reportable changes emit `ParameterStatus` on `pgwire`; unsupported
  `SET` params outside the pooler allowlist fail with `0A000`
  ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)).

---

## 9. Virtual `pg_catalog` & `information_schema`

System introspection views synthesize on demand from the active MVCC snapshot with zero shadow
tables ([`crates/rizzdb-query/src/sql/pg_catalog/`](../../crates/rizzdb-query/src/sql/pg_catalog/)):

- **Snapshot overlay:** `CatalogReader` / `CatalogStorage` maps `pg_catalog.*`, unqualified `pg_*`,
  and `information_schema.*` to reserved `TableId`s from `CATALOG_TABLE_ID_BASE = 0xFFFF_0000`
  (disjoint from user tables and `VirtualReader`), exposing them as standard `Storage` scan sources
  to `rizzdb-exec` (joins, CTEs, subqueries, and `Describe` work identically; writes fail).
- **Synthetic OID layout:** Built-in namespaces (`11` `pg_catalog`, `2200` `public`, `13100`
  `information_schema`), scalar/array types (`DataType::pg_oid`), user enums
  (`ENUM_OID_BASE = 200_000..`), and 64-bit tagged catalog objects (`1 << 48` table, `2 << 48` view,
  `3 << 48` index, `4 << 48` PK, `5 << 48` unique, `6 << 48` check, `7 << 48` FK, `8 << 48` attrdef,
  `9 << 48` sequence, `10 << 48` user namespace).
- **Reflection & helpers:** Exposes real `<table_name>_pkey` `IndexDef`s
  ([ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md)), views (`relkind = 'v'`,
  `pg_views`), typed arrays (`pg_index.indkey`/`indclass`, `pg_constraint.conkey`/`confkey`,
  `pg_class.reloptions`), schemas (`pg_namespace`), sequences/identity (`pg_sequences`,
  `attidentity`), enums (`pg_enum`, `pg_type` `typtype = 'e'`, `udt_name`), expression/partial
  indexes (`indkey = 0`, deparsed `indexprs`/`indpred`), and comments (`pg_description`,
  `obj_description`/`col_description`/`shobj_description`). Helper functions (`format_type`,
  `pg_get_indexdef`, `pg_get_constraintdef`, `pg_get_expr`, `to_regclass`) read `CatalogFnSnapshot`
  installed via `QueryCtx::with_catalog_funcs` (allocated only when `Prepared::calls_catalog()` is
  true).
