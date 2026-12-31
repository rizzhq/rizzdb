# ADR-0058 — Layered SQL dialect, PostgreSQL compatibility boundary, and multi-protocol server

- **Status:** accepted
- **Created:** 2026-12-11
- **Amends:** [ADR-0010](0010-scalar-data-types.md)
- **Amended by:** [ADR-0059](0059-tables-without-a-primary-key-via-optional-tree.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md), [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md), [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md), [ADR-0125](0125-typed-queryerrorkind-cancelkind-and-single.md)

## Context

RizzDB provides drop-in PostgreSQL v3.0 wire compatibility, `COPY FROM STDIN`, pooler session
commands, virtual `pg_catalog`/`information_schema` introspection ([ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md)), and verified ORM
support (SQLAlchemy, Drizzle, `sqlx`, `psql`, `psycopg`). Strong PostgreSQL compatibility removes
adoption friction by unlocking existing drivers, ORMs, and BI tools — yet promising 100% PostgreSQL
cloning would constrain RizzDB's single-node HTAP + Search architecture (LSM/column storage without
`VACUUM`, explicit primary keys, built-in full-text/facet indexes, and future columnar or search
transports).

We need an explicit architectural boundary now so PostgreSQL compatibility accelerates adoption
without leaking into the storage engine or causing SQL syntax conflicts with RizzDB-native features.

## Decision

1. **Strict three-layer separation (PostgreSQL never enters the core):**
   - **Layer 0 — Engine core (`rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-index`,
     `rizzdb-txn`, `rizzdb`):** Completely PostgreSQL-agnostic MVCC, LSM/column storage, and index
     engine. No PostgreSQL OIDs, catalog tables, wire framing, or PG-specific isolation semantics
     may leak below `rizzdb-sql` / `rizzdb-query` (type-to-OID metadata stays a pure formatting
     method in `rizzdb-core` per [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)).
   - **Layer 1 — RizzDB SQL (`rizzdb-sql`, `rizzdb-query`):** A single coherent SQL dialect rooted
     in standard SQL with PostgreSQL conventions (`$1`, `::`, `->`/`->>`, `ILIKE`, `ON CONFLICT`,
     `RETURNING`, `COPY`) plus **syntactically non-conflicting** RizzDB-native extensions
     (`WITH (storage = 'column')`, `USING BITMAP (... BANDS ...)`, `USING FULLTEXT`, `fts_match()`,
     `bm25()`). We do **not** split the SQL parser into competing dialect flags; new RizzDB SQL
     syntax must never collide with standard SQL/PG grammar (e.g., 3-part `a.b.c` belongs to
     `schema.table.column`, preferring PG `->`/`->>` for JSON paths).
   - **Layer 2 — PostgreSQL compatibility adapter (`rizzdb-server` + `pg_catalog.rs` overlay):**
     Sits on top of Layer 1 to provide the default client wire protocol (`pgwire` v3.0), virtual
     `pg_catalog` / `information_schema` views ([ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md)), PG catalog helper functions
     (`to_regtype`, `::regclass`, `pg_get_expr`, etc.), and pooler session GUC handling.
2. **PostgreSQL-compatible, not a PostgreSQL clone:**
   - RizzDB explicitly rejects features that conflict with its core architecture with clear errors
     (`SQLSTATE 0A000` / schema errors) rather than faking them: tables without `PRIMARY KEY`,
     physical `ctid` / `VACUUM` semantics, `PL/pgSQL` stored procedures/triggers, PostgreSQL `.so`
     C extensions, and row-level locking (`SELECT FOR UPDATE`) or `SERIALIZABLE` SSI guarantees
     when the engine provides Snapshot Isolation with first-committer-wins.
   - Where soft ORM/pooler emulation exists (ignored no-op `SET` GUCs, non-transactional DDL inside
     `BEGIN ... COMMIT`), it remains confined to Layer 2 and may expose a server-level strictness
     switch (`pg` vs. `strict`) without splitting Layer 1 SQL grammar.
   - The living feature-by-feature compatibility matrix is maintained in
     [docs/postgresql-compatibility.md](../user/reference/postgresql-compatibility.md).
3. **Default client protocol = `pgwire`, multi-protocol server architecture:**
   - `pgwire` v3.0 is the default client protocol of `rizzdb-server`.
   - Because Layer 2 is decoupled from Layer 0/1, `rizzdb-server` remains free to expose additional
     protocols alongside `pgwire` over the same `Engine` when workloads outgrow row-oriented wire
     framing (e.g., an internal binary protocol for WAL replication, Arrow Flight SQL
     for high-throughput columnar analytics, or a single-round-trip HTTP/JSON Search+Facets API).

## Consequences

- Applications can mix mainstream PostgreSQL ORMs and RizzDB-native HTAP/Search features on the same
  database and connection with zero mode switching.
- Future SQL features must check grammar compatibility against standard SQL /
  PostgreSQL and update [docs/postgresql-compatibility.md](../user/reference/postgresql-compatibility.md) as items
  move from planned to supported.
- Non-goals are documented up front so users never confuse ORM-adapter convenience with PostgreSQL
  internals.

## Amendments

### 2026-12-11

Decision 2 no longer lists tables without `PRIMARY KEY` as a non-goal: RizzDB now supports keyless
tables natively via optional `Tree::Keys` ([ADR-0059](0059-tables-without-a-primary-key-via-optional-tree.md)), leaving `Tree::Keys` empty and preserving
`RowId`-based MVCC Snapshot Isolation and multiset SQL semantics without introducing PostgreSQL
`ctid` or hidden columns.

### 2026-12-12

Decision 2's Layer-2 ORM compatibility for non-transactional catalog DDL inside explicit
`BEGIN ... COMMIT` blocks is tightened so catalog DDL never silently commits prior DML:
- When the active explicit transaction has uncommitted DML writes (`Txn::has_writes()`) or active
  savepoints, catalog DDL (`CREATE`/`DROP`/`ALTER`) is rejected **before** committing anything with
  `SQLSTATE 25001` (`active_sql_transaction`), transitioning the transaction to aborted (`25P02`) so
  `ROLLBACK` (or `COMMIT` on an aborted transaction) leaves zero prior DML committed and
  `ROLLBACK TO SAVEPOINT` recovers cleanly to the savepoint without executing the DDL.
- When no uncommitted writes and no active savepoints exist (e.g. ORM migration blocks such as
  `BEGIN; CREATE TABLE ...; CREATE INDEX ...; COMMIT;` or `BEGIN; SELECT ...; CREATE TABLE ...;`),
  the read-only snapshot is dropped without committing, the auto-commit catalog DDL executes, and a
  fresh snapshot is opened only if the DDL succeeds.

### 2026-12-13

Unified PostgreSQL identifier case-folding across Layer 1 (`rizzdb-sql`, `rizzdb-query`) and
Layer 2 (`rizzdb-server` `COPY` and `pg_catalog`/`information_schema`):
- Unquoted identifiers fold to ASCII lowercase at parse time (`parse_ident` in `rizzdb-sql` and
  `rizzdb-server/src/copy.rs`), while double-quoted identifiers preserve exact case (rejecting
  empty `""`).
- Catalog lookups, column uniqueness, `CHECK` column references, SQL binding, aliases, CTEs, and
  index names all compare with exact (`==`) matching so `CREATE TABLE Foo (ID INT)` resolves
  unquoted `foo`/`FOO` and `id`/`ID`, rejects `"Foo"` (`42P01`) and `"ID"` (`42703`), and allows
  quoted `"Mixed"` / `"Col"` to coexist with lowercase `col`.
- Expanded `pgwire` `SQLSTATE` mapping so user-facing schema, DML, type, and limit errors map to
  standard PostgreSQL classes (`22001`, `42P01`, `42701`, `42704`, `42804`, `42601`, `42P16`,
  `2BP01`, `25006`, `0A000`, `54000`, `53000`) instead of `XX000`.

### 2026-12-13

Closed Layer 1 & Layer 2 PostgreSQL semantic parity gaps across arrays, numeric/JSON/float8 types,
and query edge cases:
- **PostgreSQL array literal encoding & 3VL:** SQL `ARRAY[...]` values serialize using canonical
  PostgreSQL `{...}` array syntax with double-quoting and backslash escaping for commas, quotes,
  backslashes, braces, whitespace, empty strings, and literal `"NULL"` (while SQL `NULL` emits
  unquoted `NULL`). Array indexing (`[1]`), `ARRAY_TO_STRING` (including optional 3rd `null_string`),
  and all six quantified comparison operators (`=`, `<>`, `<`, `<=`, `>`, `>=` with `ANY`/`SOME`/`ALL`)
  parse structured elements via a dedicated state-machine parser and evaluate typed three-valued
  logic (`2 <> ALL('{1,NULL}')` -> `NULL`, `1 = ANY('{NULL,1}')` -> `true`).
- **Exact `NUMERIC`, JSON precision, and IEEE-754 `float8`:** Scientific-notation numeric literals
  (`1e-1`) lex as exact `Decimal` when representable (falling back to `Float` for large exponents),
  bare `::numeric` preserves natural scale (`PG_CAST_NUMERIC`), `serde_json` uses
  `arbitrary_precision` so JSON preserves exact integer/decimal lexemes, `float8` accepts and
  formats PostgreSQL `'NaN'`/`'Infinity'`/`'-Infinity'` across SQL and `COPY` with IEEE-754
  propagation and `round_ties_even()`, `SUM(int)` widens to exact `Decimal` on `i64` overflow in
  SQL, untyped string literals parse through `DataType::parse_assignment_value` for `bytea`/`json`/
  `timestamp`/`float8` in `INSERT`/`UPDATE`, and `timestamp::text` formats with a space separator.
- **Query & DML edge cases:** Enforced `SELECT DISTINCT` `ORDER BY` select-list validation
  (`SQLSTATE 42P10`), added `GROUP BY` output-alias resolution, added `SELECT t.*` qualified
  wildcards, and padded omitted trailing columns with `DEFAULT`/`NULL` in short columnless `INSERT`.

### 2026-12-14

`SUM` of integers no longer widens to `Decimal` on `i64` overflow. It is described as `int8`,
and a total past `i64` fails with `NumericOverflow` (`22003`); a total that passes `i64` only on
the way is still exact. Widening made the result type depend on the data: the statement was
described as `int8` but returned `numeric`, so a binary-format client decoded a wrong number.
The error matches PostgreSQL's `sum(int4)` ("bigint out of range"). PostgreSQL types
`sum(int8)` as `numeric`; matching that needs the declared column width in expression typing
.

### 2026-12-20

Declared integer and floating-point widths (`int2`/`smallint`, `int4`/`integer`, `int8`/`bigint`,
`float4`/`real`, `float8`/`double precision`) now flow end-to-end from storage and `pg_catalog`
through SQL expression typing, operators, aggregates, and `pgwire` `RowDescription` OIDs
(`21`/`23`/`20`/`700`/`701`) within the single Layer 1 SQL dialect:

- **Width-preserving arithmetic & literals:** Integer literals in `i32::MIN..=i32::MAX` type as
  `int4` (`Int32`) and larger literals fitting `i64` as `int8` (`Int64`). Same-width arithmetic
  preserves width (`int2 op int2 -> int2`, `int4 op int4 -> int4`, `int8 op int8 -> int8`,
  `float4 op float4 -> float4`) with checked overflow (`SQLSTATE 22003`); mixed widths widen to
  the wider integer type or `float8` (including `int*`/`numeric` + `float4` -> `float8`), matching
  PostgreSQL.
- **Aggregate typing (deliberate `keep` on `SUM(int8)` and `AVG(int*)`):** `SUM(int2)`,
  `SUM(int4)`, and `SUM(int8)` all return `int8` (`Int64`) accumulated in `i128` with checked
  `22003` overflow rather than widening `SUM(int8)` to `numeric` (keeping fast fixed-width integer
  aggregation and a single integer `SUM` contract); `SUM(float4)` returns `float4`; `AVG` over any
  integer or floating-point width returns `float8` (`AVG(numeric)` remains exact `Decimal`).
- **Introspection:** Added `pg_typeof(expr)` returning PostgreSQL `format_type` names while
  strictly evaluating its argument (e.g. `pg_typeof(1/0)` raises `22012`), matching PostgreSQL.

### 2026-12-20

Clarified DML subquery support and three intentional Layer 1 dialect differences (`keep`) within the
single coherent SQL dialect:

- **Subqueries in DML clauses (`DIFF-18`, `close`):** `INSERT ... VALUES`, `UPDATE ... SET`,
  `ON CONFLICT DO UPDATE` (`SET` and `WHERE`), and `INSERT`/`UPDATE`/`DELETE ... RETURNING` now bind
  and execute both uncorrelated and correlated subqueries against the pre-statement snapshot
  (matching PostgreSQL's statement-level snapshot visibility and cardinality error `21000`), while
  `CHECK` constraints and `DEFAULT` expressions continue to reject subqueries.
- **Canonical float zero (`DIFF-05`, `keep`):** `-0.0::float4`/`-0.0::float8` canonicalizes to `0`
  so equality, hashing, B-tree/index keys, and `::text` output agree without signed-zero edge cases.
- **Integer-only `LIMIT` (`DIFF-16`, `keep`):** `LIMIT` requires an integer expression and rejects
  fractional values such as `LIMIT 1.5` instead of silently rounding them.
- **Strict assignment casts (`DIFF-24`, `keep`):** `INSERT`/`UPDATE` rejects implicit lossy
  float/decimal-to-integer (`1.5 -> int`) and cross-domain integer-to-text (`123 -> text`)
  assignments; callers must write explicit casts (`::int`, `::text`). Untyped string literals and
  lossless integer/float widening remain accepted.
- **`ARRAY(SELECT ...)` (`DIFF-08`):** continues to serialize as PostgreSQL
  `{...}` text (`OID 25`) until native typed SQL `ARRAY` columns and wire OIDs (`_int4`, `_text`,
  etc.) land with native array support ([ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)).

### 2026-12-20

Completed the PostgreSQL behavioural difference review (`DIFF-01`–`DIFF-41` in
`docs/postgresql-compatibility.md`) within the single coherent SQL dialect (no split "modern vs.
PostgreSQL quirks" mode):

- **Intentional `keep` decisions recorded:**
  - **`CHAR(n)` padding semantics (`DIFF-06`):** `CHAR(n)` pads to `n` characters on write and is
    stored, compared, and measured (`length()`) as `Text` (`OID 25`) rather than PostgreSQL's
    blank-ignoring `bpchar` (`OID 1042`), avoiding a duplicate string type whose equality ignores
    trailing whitespace.
  - **Unified canonical `JSON` / `JSONB` (`DIFF-07`):** `JSON` and `JSONB` share one canonical
    storage representation (sorted object keys, last key wins, arbitrary-precision numbers) and
    support `=`, avoiding unindexed raw-text `JSON` parsing overhead on every query.
  - **C-locale UTF-8 byte order (`DIFF-22`):** String ordering and indexes always use deterministic
    UTF-8 byte order (matching PostgreSQL's `C` locale), avoiding OS/ICU collation drift across
    hosts and index corruption on libc upgrades.
  - **Core wire OIDs for `VARCHAR(n)` and virtual `pg_catalog` (`DIFF-26`, `DIFF-35`):** `VARCHAR(n)`
    enforces length bounds and truncation on write/cast while reporting `text` (`OID 25`) on the
    wire; virtual `pg_catalog` views emit core wire OIDs (`text`/`int8`/`int4`/`bool`) rather than
    PostgreSQL-internal `name`/`"char"`/`oid` types while preserving standard ORM reflection values.
  - **Unsupported `SET` GUCs (`DIFF-32`):** Session GUCs required by poolers and drivers are
    supported or accepted via the pooler allowlist; unsupported or unknown `SET` parameters fail
    with `0A000` (`feature_not_supported`) rather than maintaining PostgreSQL's 350+ GUC registry.
- **Small `close` items completed:**
  - **`DIFF-10`:** Added PostgreSQL 16+ radix integer literals (`0x`/`0o`/`0b`), `_` digit
    separators, trailing-junk rejection, and `E'...'`/`e'...'` escape string literals in
    `rizzdb-sql/src/lexer.rs`.
  - **`DIFF-23`:** Mapped operator/type/grouping errors in `rizzdb-server/src/wire.rs` to standard
    PostgreSQL SQLSTATEs (`42883`, `42804`, `42803`) alongside `42P10`, `42702`, and `42712`.
  - **`DIFF-28`:** Allowed `ALTER TABLE t ADD COLUMN c <type> NOT NULL` (without `DEFAULT`) when
    `t` has zero visible rows (with FCW commit validation against concurrent inserts), and raised
    `Error::NullViolation` (`23502`) when `t` is non-empty.

### 2026-12-12 — [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

Promotes DDL inside `BEGIN ... COMMIT` from non-transactional Layer 2 behavior to full transactional PostgreSQL semantics.

### 2026-12-15 — [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md)

Supports PostgreSQL `SELECT ... FOR UPDATE/SHARE` (`NOWAIT` / `SKIP LOCKED`) row locking instead of rejecting it as a non-goal.

### 2026-12-20 — [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md)

Closes `DIFF-08` by typing `ARRAY[...]` and `ARRAY(SELECT ...)` as native `DataType::Array(T)` with PostgreSQL array wire OIDs.

### 2026-12-20 — [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)

Adds multi-schema `search_path`, persistent sequences (`SERIAL`/`IDENTITY`), native `UUID`/`TIMESTAMPTZ`, and `COPY ... TO STDOUT`.

### 2026-12-23 — [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

Replaces ad-hoc `SET` handling with a PostgreSQL 4-state transactional `GucStack` (`SET`, `SET LOCAL`, `RESET`, savepoints, `ParameterStatus`).

### 2026-12-29 — [ADR-0125](0125-typed-queryerrorkind-cancelkind-and-single.md)

Replaces substring-based `pgwire` SQLSTATE classification with typed `QueryErrorKind`, `SchemaErrorKind`, and `CancelKind` enums.
