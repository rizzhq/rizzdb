# PostgreSQL Compatibility & RizzDB SQL Matrix

RizzDB follows a layered architecture ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)):

- **Layer 0 (Engine core):** PostgreSQL-agnostic MVCC, row/column LSM storage, and indexes.
- **Layer 1 (RizzDB SQL):** One coherent SQL dialect using PostgreSQL conventions (`$1`, `::`,
  `->`/`->>`, `ILIKE`, `ON CONFLICT`, `RETURNING`, `COPY`) plus non-conflicting RizzDB-native
  HTAP and Search extensions.
- **Layer 2 (PostgreSQL adapter):** Default `pgwire` v3.0 protocol (`rizzdb-server`), virtual
  `pg_catalog` / `information_schema` overlay ([ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md)),
  and pooler session commands.

RizzDB is **PostgreSQL-compatible for cloud applications and ORMs, not a PostgreSQL clone.** This
matrix tracks what is supported today, what is planned, and what is intentionally out of scope.

---

## 1. Wire Protocol, Poolers & Drivers

| Capability | Status | Notes |
| --- | --- | --- |
| PostgreSQL v3.0 wire (`Simple` & `Extended` Query, `Parse`/`Bind`/`Describe`/`Execute`/`Sync`, binary & text formats, `CancelRequest`) | **Supported** | Default protocol in `rizzdb-server` |
| Streaming `DataRow` framing (bounded memory) | **Supported** | Streams large result sets without full-result RAM buffering |
| `SCRAM-SHA-256` auth (default) + TLS (`rustls`, optional `require_tls`) | **Supported** | [ADR-0055](adr/0055-server-scram-sha-256-auth-and-safe-default.md) |
| Connection pooler commands (`SET`, `SHOW`, `RESET ALL`, `DISCARD ALL`, `DEALLOCATE`) | **Supported** | Verified with `sqlx::PgPool`, `psycopg_pool`, SQLAlchemy `QueuePool`, `pg.Pool`; unsupported `SET` GUCs are session-level no-ops where required by poolers |
| Async pub/sub (`LISTEN`, `UNLISTEN`, `NOTIFY`) | **Non-goal** | Rejected with `0A000` (`Unsupported`); not implemented in `rizzdb-server` |
| `COPY ... FROM STDIN` (`text` & `csv`) | **Supported** | Verified with `psycopg` v3 `copy()` and `psql \copy` (`6.3–6.4×` faster than 500-row `INSERT` batches) |
| `COPY ... TO STDOUT` / `COPY BINARY` | **Planned** | `COPY TO STDOUT` tracked in `ISS-6bgk` (`MS-0023`); `COPY BINARY` is a non-goal |
| Logical / physical PG replication protocol | **Non-goal** | RizzDB uses an internal binary WAL replication protocol (`MS-0025`, `ISS-0021`) |
| Columnar wire / single-RTT Search+Facets API | **Future option** | Additive protocols (e.g., Arrow Flight SQL or HTTP Search API) alongside `pgwire` (`ADR-0058`) |

## 2. Data Types & Expressions

| Capability | Status | Notes |
| --- | --- | --- |
| `INT`/`BIGINT`/`SMALLINT`/`INT2`/`INT4`/`INT8`, `FLOAT8`, `BOOL` (full PG input literals `'t'/'f'/'y'/'yes'/'n'/'no'/'on'/'off'/'of'/'1'/'0'`), `TEXT`/`VARCHAR(n)`/`CHAR(n)`, `BYTEA`, `DATE`, `TIMESTAMP`, `JSON`/`JSONB` | **Supported** | Fixed-width `Int64`/`Float64` internals; PG type aliases normalized; exact `22003`/`22007`/`22008`/`22P02` SQLSTATEs; `Float64 -> Int64` rounds half-to-even |
| Exact 128-bit `DECIMAL(p, s)` / `NUMERIC(p, s)` (`+`, `-`, `*`, `/`, `%`, mixed-scale coercion, `AVG(numeric)`, scientific notation text input) | **Supported** | Up to 38 digits (`1 ≤ p ≤ 38`, `0 ≤ s ≤ p`); one decimal scale per expression: division keeps `max(s1, s2, 16)` fractional digits (`1.00 / 3` is `0.3333333333333333`; PostgreSQL's per-value `select_div_scale` gives 20) and `AVG(numeric(p, s))` the same scale within the input's integer digits; bare `::numeric` of text, floats or JSON has 16 places, half-away-from-zero scale rounding on `INSERT`/`UPDATE`/`COPY`/`DEFAULT`/`CAST`, lossless predicates, exact `NUMERIC` return from `AVG(numeric)`; typed `CASE`/`COALESCE` branches without a common type fail when bound; values exceeding 38 digits raise `22003` ([ADR-0010](adr/0010-p0-data-types.md), [ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)) |
| `SERIAL` / `BIGSERIAL` / `SMALLSERIAL` type aliases | **Partial** | Mapped to `Int64` (explicit PK values; auto-incrementing sequences tracked in `ISS-6bgk`) |
| `::` casts, `CAST(...)`, typed literals (`BOOL`/`TEXT`/`DATE`/`TIMESTAMP`/`NUMERIC`/`JSON '...'`), `\|\|`, `%`, `ILIKE`, `LIKE` (default `\` escape & `ESCAPE`), POSIX regex (`~`, `!~`, `~*`, `!~*`, lazy quantifiers, `2201B`), `IS [NOT] TRUE/FALSE/UNKNOWN`, `IS [NOT] DISTINCT FROM`, `COALESCE`, `NULLIF`, `GREATEST`, `LEAST`, `CASE`, `TRIM(... FROM ...)`, `SUBSTRING(... FROM ... FOR ...)`, `CHARACTER_LENGTH`, `OCTET_LENGTH`, `STRPOS`, `LEFT`, `RIGHT`, `REVERSE`, `REPLACE`, `REPEAT`, `CONCAT`/`CONCAT_WS`, `SQRT`/`POWER`/`EXP`/`LN` (`2201E`/`2201F`), `EXTRACT`, `DATE_TRUNC`, `NOW`/`CURRENT_DATE` | **Supported** | Live differential-tested against pinned PostgreSQL 19 (`tests/pg_regress/*.sql`) |
| JSON operators (`->`, `->>`, negative array indexing, `json_extract`, `json_build_object` / `jsonb_build_object`) | **Supported** | Prefer PG `->`/`->>` over 3-part dot paths (`a.b.c` is reserved for `schema.table.column`) |
| Native SQL `ARRAY` types, `array_agg(... ORDER BY ...)`, `unnest`, `generate_subscripts` | **Planned** | Tracked in `ISS-bkqg` (`MS-0023`); catalog array columns currently format as PG text |
| `UUID`, `TIMESTAMPTZ` (timezone-aware), `INTERVAL`, `ENUM`, composite/range/domain types | **Planned / Backlog** | `UUID` & `TIMESTAMPTZ` tracked in `ISS-6bgk` (`MS-0023`) |

## 3. DDL, Constraints & Transactions

| Capability | Status | Notes |
| --- | --- | --- |
| `CREATE TABLE` / `DROP TABLE` / `ALTER TABLE ADD/DROP/RENAME COLUMN`, `IF [NOT] EXISTS` | **Supported** | Supports explicit single/composite `PRIMARY KEY` (automatically `NOT NULL`) as well as tables without `PRIMARY KEY` ([ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md)) |
| `NOT NULL`, `PRIMARY KEY`, `UNIQUE`, column `DEFAULT`, `CHECK` | **Supported** | Persisted in catalog ([ADR-0056](adr/0056-catalog-persistence-for-sql-defaults-and-check.md)); `CREATE TABLE (... UNIQUE ...)` builds empty indexes synchronously |
| `FOREIGN KEY` (`RESTRICT`, `NO ACTION`, `CASCADE`, `SET NULL` on `DELETE`/`UPDATE`, composite `MATCH SIMPLE`) | **Supported** | Enforced atomically under MVCC (including concurrent parent `UNIQUE`-`UPDATE` vs child `COPY`); live PG 19 & `pg_isolation`-verified |
| `BEGIN` / `COMMIT` / `ROLLBACK`, `SAVEPOINT` / `RELEASE` / `ROLLBACK TO` (including quoted case-sensitive names) | **Supported** | Snapshot Isolation with first-committer-wins (embedded and pgwire); multi-statement Simple Query batches and Extended Query pipelines run atomically in an implicit transaction up to end-of-query / `Sync` |
| Transactional DDL inside explicit `BEGIN ... COMMIT` | **Supported** | Staged catalog overlay with atomic single-frame WAL commit across embedded `Connection` and `pgwire` ([ADR-0060](adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)); supports interleaved DDL + DML, `ROLLBACK`, and `ROLLBACK TO SAVEPOINT`, with FCW conflict detection (`40001`). `CHECKPOINT` and `COMPACT` remain disallowed inside transaction blocks |
| Tables without `PRIMARY KEY` | **Supported** | Optional `Tree::Keys` ([ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md)); zero PK-tree overhead, multiset semantics with `RowId`-level MVCC |
| `SELECT ... FOR UPDATE / FOR NO KEY UPDATE / FOR SHARE / FOR KEY SHARE [NOWAIT \| SKIP LOCKED]` | **Supported** | Row locks with waiting, `lock_timeout` / `NOWAIT` (`55P03`), deadlock detection (`40P01`), and Snapshot Isolation conflict detection (`40001`, [ADR-0082](adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)) |
| Advisory locks, `LOCK TABLE` | **Non-goal** | Engine uses optimistic MVCC Snapshot Isolation with row locks only |
| `READ COMMITTED` / `SERIALIZABLE` (SSI) isolation modes | **Non-goal / Backlog** | Engine runs Snapshot Isolation (first-committer-wins; `G0`, `G1a`, `G1b`, `G1c`, `OTV`, `PMP`, `P4`, `G-single`, `G-SIa`, `G-SIb` prevented; `G2-item`/`G2` documented SI boundary until post-v1 SSI `ISS-0023`) |
| `PL/pgSQL`, stored procedures, SQL triggers, `CREATE EXTENSION` (`.so`), `INHERITS`, `VACUUM`, `ctid`, immutable PK `UPDATE` (`ADR-0005`) | **Non-goal** | Conflicts with safe-Rust LSM/column core |

## 4. Queries, DML & Introspection

| Capability | Status | Notes |
| --- | --- | --- |
| `SELECT`, `INNER` (incl. complex `ON` expressions) / `LEFT` / `CROSS` joins, `GROUP BY`, `HAVING`, `ORDER BY` (`NULLS FIRST/LAST`), `DISTINCT`, parameterized/expression `LIMIT`/`OFFSET`, non-recursive `WITH` CTEs | **Supported** | Vectorized execution with ordered/bitmap/FTS pushdown |
| `INSERT ... VALUES` (arbitrary expressions), `INSERT ... SELECT`, `UPDATE`, `DELETE` | **Supported** | DQE-verified against PostgreSQL 19 |
| `INSERT ... ON CONFLICT DO NOTHING \| DO UPDATE` (`EXCLUDED.*`, `WHERE`, `21000`) & `RETURNING` on `INSERT`/`UPDATE`/`DELETE` | **Supported** | Embedded and pgwire |
| `UNION [ALL]`, scalar/IN/uncorrelated `EXISTS` subqueries, derived tables | **Supported** | `INTERSECT`/`EXCEPT`, `RIGHT`/`FULL` joins, general correlated subqueries, `VIEW`, `WITH RECURSIVE`, and window functions (`OVER`) are planned in `MS-0023` (`ISS-xwph`, `ISS-hxbe`, `ISS-tqcm`) |
| Virtual `pg_catalog` & `information_schema` overlay, `::regclass`, `to_regtype`, `to_regclass`, `psql \dt`/`\dn`/`\di`/`\d` | **Supported** | Snapshot-derived, zero storage overhead ([ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md)) |
| Multiple user schemas (`CREATE SCHEMA`) | **Planned / Backlog** | `public`, `pg_catalog`, and `information_schema` supported today; `CREATE SCHEMA` tracked in `ISS-6bgk` |

## 5. RizzDB-Native SQL Extensions (Layer 1)

These extensions use standard SQL/PG-compatible syntax slots so they coexist seamlessly with
PostgreSQL ORMs on the same database:

| Extension | Syntax | Purpose |
| --- | --- | --- |
| Per-table storage layout | `CREATE TABLE ... WITH (storage = 'column' \| 'row')` | Choose authoritative column-primary or row-primary LSM per table ([ADR-0035](adr/0035-resident-projections-retired.md)) |
| Ordered indexes | `CREATE [UNIQUE] INDEX ... USING ORDERED (col ASC\|DESC, ...)` | Range/equality scans and `ORDER BY ... LIMIT` Top-N pushdown |
| Bitmap / facet indexes | `CREATE INDEX ... USING BITMAP (col, num BANDS (...), json_col.path)` | Disjunctive roaring-bitmap faceted filtering |
| Full-text search | `CREATE INDEX ... USING FULLTEXT (text_col, json_col)`, `fts_match('...')`, `MATCH (...) AGAINST (...)`, `bm25()` | Disk-backed Block-Max WAND search + BM25 ranking ([ADR-0052](adr/0052-sql-full-text-search-predicates-and-bm25-ranking.md)) |
| Online maintenance & backup | `CHECKPOINT`, `COMPACT`, `BACKUP TO '...'` | Explicit durability/compaction/online backup (gated on pgwire by `--allow-maintenance`, [ADR-0054](adr/0054-sql-checkpoint-and-compact-maintenance.md)) |

## 6. Verified ORM, Client, Live PostgreSQL 19 & PCI Scorecard

- **Wire identity:** `rizzdb-server` advertises `server_version = "19.0 (RizzDB)"` /
  `server_version_num = 190000` (`VERSION()` = `"PostgreSQL 19.0 (RizzDB)"`) with PG 19
  `pg_catalog` reflection columns (`pg_constraint.conenforced`/`conperiod`,
  `pg_publication_rel.prexcept`, `pg_publication.puballsequences`) and PG 19 SQL-standard
  `FOREIGN KEY` SQLSTATEs (`23001` on `RESTRICT`, `23503` on `NO ACTION` and missing parent).
- **ORM & client harness (`scripts/verify-orm-compat.py --require-all`, nightly job `orm-compat`):**
  **322 passed, 0 failed** across 32 unmodified upstream `sqlalchemy.testing.suite` classes (284
  passed), SQLAlchemy 2.x ORM + `inspect()`, Drizzle ORM 0.45, Rust `sqlx::PgPool`, `psql 19`,
  and `psycopg 3.3` + `psycopg_pool`.
- **Live PostgreSQL 19 differential, fuzzing & isolation harness (`scripts/verify-pg-compat.py --expect-pg-major 19`, nightly job `pg-compat`):**
  launches an isolated pinned PostgreSQL 19 instance alongside `rizzdb-server` and enforces 0
  failures across **32** adapted `tests/pg_regress/*.sql` files (including Tiny TPC-H) in `row` &
  `column`, SQLancer TLP + NoREC + DQE + 3-table `JOIN`/`HAVING`/`DISTINCT` 4-way oracles,
  schema-aware `SQLsmith` AST fuzzer over `pgwire`, complete Kleppmann Hermitage SI suite +
  multi-threaded Elle black-box SI cycle checker (including `SIGKILL`+restart) + **7** adapted
  `tests/pg_isolation/*.spec` concurrent specs, and `pgwire` binary / `25P02` / `SQLSTATE` /
  independent-reader parity.
- **In-tree `sqllogictest` external corpora (`crates/rizzdb-query/tests/slt/`):** includes
  PostgreSQL-dialect SQLite `sqllogictest` (`onlyif`/`skipif postgresql`, `valuesort`,
  `hash-threshold`), Apache DataFusion `pg_compat`, and DuckDB SQLancer/Rigger minimized
  regressions across `Reference`, `Lsm`, and `Column` storage.
- **PostgreSQL Compatibility Index (PCI) Scorecard (`scripts/pg_pci_scorecard.py`):** **81.5%**
  across 12 categories (`49` full, `3` partial, `10` unsupported / planned / non-goal out of 62
  evaluated items), synced with the machine-checked `@skip[non-goal:* | planned:ISS-XXXX]`
  manifest (**107** structured annotations across 32 `pg_regress` files and 7 `pg_isolation`
  specs: `76` `non-goal:*`, `31` `planned:ISS-XXXX`, 0 untagged).

---

## 7. Behavioural Difference Catalogue (Supported Features vs. PostgreSQL 19)

Every known behavioural difference in **supported** features, verified live against pinned
PostgreSQL 19.0 (`scripts/verify-pg-compat.py --expect-pg-major 19` + targeted differential
probes). Decisions are finalized and pinned with tests in `MS-0034` (`ISS-208r`).

### 7.1 Types & Literals

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref |
| --- | --- | --- | --- | --- | --- |
| `DIFF-01` | `SELECT s, i, b FROM t` (`SMALLINT`/`INT`/`BIGINT`); `SELECT i + 2147483647` | OIDs `21`/`23`/`20`; `i + 2147483647` fails `22003` (`integer out of range`) | All integer columns/literals described as OID `20` (`int8`); `i + 2147483647` succeeds as `i64` | Typed drivers (Rust `sqlx`, Go `pgx`) expect `i16`/`i32` for `SMALLINT`/`INT` columns and `i32` for small literals | Pending (`ISS-hn93`) |
| `DIFF-02` | `SELECT id FROM t WHERE id = '1'`; `DATE '2026-01-01' = '2026-01-01'`; `TRUE = 'true'` | Succeeds (untyped string literal takes the other operand's type; bad text fails `22P02`) | Fails `42601`: `comparison of <T> with Text` (except `pg_catalog` OID rewrite) | Queries comparing typed columns to quoted literals fail unless cast explicitly | Pending (`ISS-g946`) |
| `DIFF-03` | `SELECT 1.00 / 3, 100000.00 / 3`; `SELECT AVG(d) FROM t` (`NUMERIC(10, 2)`) | Per-value `select_div_scale`: `0.33333333333333333333` (20 digits), `33333.333333333333` (12 digits) | Static scale `max(s1, s2, 16)`: both return 16 fractional digits (`AVG` narrows to `38 - (p - s)`) | Trailing fractional digit count differs on `NUMERIC` division and `AVG(NUMERIC)` | `keep` ([ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)) |
| `DIFF-04` | `SELECT '1.5'::numeric, '1.50'::numeric` | Natural scale preserved: `1.5`, `1.50`; arbitrary precision + `NaN`/`Infinity` | Fixed scale 16: `1.5000000000000000`; max 38 digits, no `NaN`/`Infinity` (`22003`) | Text formatting of bare `::numeric` casts carries 16 fractional digits; >38-digit decimals error | `keep` ([ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)) |
| `DIFF-05` | `SELECT -0.0::float8, (-0.0::float8)::text` | `-0.0`, `'-0'` | `0.0`, `'0'` (negative zero normalized) | Signed zero lost on float8 output and `::text` | `close` (`ISS-vper`) |
| `DIFF-06` | `SELECT 'a'::char(4) = 'a'::char(2), length('xy'::char(4))` | `true`, `2` (`bpchar` OID `1042` ignores trailing spaces in equality and `length`) | `false`, `4` (`char(n)` padded on write, stored/compared as `text` OID `25`) | `CHAR(n)` comparisons and `length()` treat padding spaces as significant | Pending (`ISS-208r`) |
| `DIFF-07` | `SELECT j::text, j = j FROM t` (`j JSON` with `'{"b":1, "a":2, "a":3}'`) | `json` preserves raw whitespace/duplicate keys (`{"b":1, "a":2, "a":3}`); `j = j` fails `42883` | `json` and `jsonb` both canonicalize keys (sorted, last-key-wins: `{"a":3,"b":1}`) and support `=` | `json` loses original key order/duplicates/whitespace, while `json = json` works without casting to `jsonb` | Pending (`ISS-208r`) |
| `DIFF-08` | `SELECT ARRAY(SELECT id FROM t ORDER BY id)` | Typed `int4[]` (OID `1007`), decoded as `[1, 2]` | `text` (OID `25`), decoded as `'{1,2}'` | Drivers receive a raw string instead of a typed array | `close` (`ISS-vper` / `ISS-bkqg`) |
| `DIFF-09` | `SELECT * FROM generate_series(1.5, 3)` | Returns `NUMERIC` rows `1.5`, `2.5` | Fails `42601`: `this statement shape is not supported` | Decimal `generate_series` fails | `close` (`ISS-y4y6`) |
| `DIFF-10` | `SELECT 0x10`; `SELECT E'a\nb'` | `16` (PG 16+ radix literals); `'a\nb'` (escape string) | `0x10` parses as `0 AS x10` (returns `0`); `E'...'` fails `42601` | `0x10` silently returns `0` with alias `x10` instead of `16` or error; `E'...'` rejected | Pending (`ISS-208r`) |

### 7.2 Expression & Aggregate Result Types, Naming & Planning (`EXPLAIN`)

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref |
| --- | --- | --- | --- | --- | --- |
| `DIFF-11` | `SELECT SUM(b) FROM t` (`b BIGINT`, total > `i64::MAX`) | Returns `NUMERIC` (OID `1700`), succeeds past `i64::MAX` | Returns `int8` (OID `20`), fails `22003` past `i64::MAX` | `SUM(BIGINT)` returns `int8` instead of `numeric` and overflows past `i64::MAX` | Pending (`ISS-hn93`, [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)) |
| `DIFF-12` | `SELECT AVG(i) FROM t` (`i INT` or `BIGINT`) | Returns `NUMERIC` (OID `1700`, `150.0000000000000000`) | Returns `float8` (OID `701`, `150.0`) | `AVG` of integer columns returns IEEE-754 `float8` instead of exact `numeric` | Pending (`ISS-hn93`, [ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)) |
| `DIFF-13` | `SELECT id, CASE WHEN id = 1 THEN 10 ELSE id END FROM t ORDER BY id` | `CASE` column named `id`; `ORDER BY id` fails `42702` (ambiguous) | `CASE` column named `expr_1`; `ORDER BY id` succeeds | Clients accessing `CASE` by column name or relying on ambiguity check see different output | `close` (`ISS-cajm`) |
| `DIFF-14` | `SELECT 1, SUM(i), COUNT(*), COALESCE(1, 2), CURRENT_DATABASE()` | Column names `?column?`, `sum`, `count`, `coalesce`, `current_database` | Column names `expr_0`, `sum(i)`, `count(*)`, `expr_3`, `expr_4` | Clients/ORMs looking up unaliased expression/aggregate columns by PG default name fail | Pending (`ISS-208r`) |
| `DIFF-15` | `SELECT * FROM a, a`; `SELECT * FROM a NATURAL JOIN b`; `JOIN b ON b.id = (SELECT MAX(c.id) FROM c WHERE c.z = a.x)` | Duplicate `FROM` fails `42712`; duplicate right `NATURAL` fails `42702`; `NATURAL *` lists common cols first; correlated `JOIN ON` subquery succeeds | Duplicates accepted; `NATURAL *` keeps left order; correlated `JOIN ON` fails `42601`; `JOIN ... USING` rejected | Wrong column order or missing error on duplicate aliases/`NATURAL JOIN`; correlated `JOIN ON` rejected | `close` (`ISS-tvpm`) |
| `DIFF-16` | `SELECT id FROM t ORDER BY id LIMIT 1.5` | Succeeds (rounds `1.5` to `2`) | Fails `42601`: `LIMIT expression must evaluate to Int64` | Fractional `LIMIT` expressions rejected | `close` (`ISS-vper`) |
| `DIFF-17` | `SELECT a, COUNT(*) FROM t GROUP BY 5` / `GROUP BY 0` | Fails `42P10` (`GROUP BY position ... is not in select list`) | Fails `42601` (valid `GROUP BY 1` works, but out-of-range uses `42601` instead of `42P10`) | Error SQLSTATE differs (`42601` vs `42P10`) | `close` (`ISS-07x4`) |
| `DIFF-18` | `INSERT INTO t VALUES (1, (SELECT MAX(x) FROM a))`; `UPDATE t SET z = (SELECT ...)`; `... RETURNING (SELECT ...)` | Succeeds | Fails `42601` (subqueries rejected in `VALUES`, `UPDATE SET`, `RETURNING`) | Scalar subqueries in DML clauses fail | `close` (`ISS-vper`) |
| `DIFF-19` | `EXPLAIN SELECT a.name, SUM(b.y) FROM a JOIN b ON b.id = a.id GROUP BY a.name` | PG plan format with `Group Key: a.name` and `SUM(b.y)` | RizzDB plan format (intentional) but prints wrong labels `group=[id] aggs=[SUM(x)]` | `EXPLAIN` output over join+aggregate mislabels columns (`EXPLAIN` on scalar `WHERE`/expr `GROUP BY` `ISS-33jz` now succeeds) | `close` (`ISS-8dq7`, verify `ISS-33jz`) |
| `DIFF-20` | `SELECT a.id, b.id FROM a JOIN b ON a.x = b.x + 10` | Hash join | Nested loop join (same rows, quadratic scaling) | Performance cliff on expression-key equi-joins | `close` (`ISS-y4y6`) |

### 7.3 NULL & Comparison Semantics

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref |
| --- | --- | --- | --- | --- | --- |
| `DIFF-21` | `SELECT 9007199254740993 = 9007199254740992.0::float8` | `true` (promotes `int8` to `float8`, losing precision above $2^{53}$) | `false` (exact `Int64`/`Float64` comparison via `sql_cmp_mixed`) | RizzDB is strictly more exact above $2^{53}$; differs if a client expects PG's lossy float promotion | Pending (`ISS-208r`, amend [ADR-0062](adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md) note) |
| `DIFF-22` | `SELECT 'a' < 'B', 'A' < 'a'` (non-`C` locale DB) | Locale-dependent collation ordering | Always UTF-8 byte order (matches PG `C` locale) | Non-`C` OS collations are unsupported | `keep` ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)) |
| `DIFF-23` | `SELECT id = 'abc'::text FROM t` | Fails `42883` (`operator does not exist: integer = text`) | Fails `42601` (`invalid query: comparison of Int64 with Text`) | Type/operator/column-ref errors often report `42601` (`syntax_error`) instead of `42883`/`42804`/`42P10` | Pending (`ISS-208r`) |

### 7.4 Casts & Assignment Casts

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref |
| --- | --- | --- | --- | --- | --- |
| `DIFF-24` | `INSERT INTO t_int VALUES (1, 1.5)`; `INSERT INTO t_txt VALUES (1, 123)` | Succeeds (assignment cast rounds `1.5 -> 2`, formats `123 -> '123'`) | Fails `42804` (`type mismatch`) | `INSERT`/`UPDATE` with numeric-to-int, float-to-int, or int-to-text requires explicit `CAST` | `close` (`ISS-vper`) |
| `DIFF-25` | `SELECT '_t_a'::regclass`; Describe `SELECT $1::regclass` | OID `2205` (`regclass`), text `'_t_a'`; param OID `2205` | OID `20` (`int8`), numeric OID `100001`; param OID `25` (`text`) | Clients expecting `regclass` OID/name formatting receive raw numeric OID | `close` (`ISS-yryk`) |
| `DIFF-26` | `SELECT 'abcdef'::varchar(3)` | Value `'abc'`, OID `1043` (`varchar`) | Value `'abc'`, OID `25` (`text`) | Wire OID is `text` (`25`) instead of `varchar` (`1043`); truncation & write length checks match | Pending (`ISS-208r`) |

### 7.5 DDL & Constraints

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref |
| --- | --- | --- | --- | --- | --- |
| `DIFF-27` | `UPDATE t SET id = 99 WHERE id = 1` (`id` is `PRIMARY KEY`) | Succeeds (deletes + reinserts row) | Fails `0A000` (primary keys are immutable) | Applications cannot mutate PK columns in place | `keep` ([ADR-0005](adr/0005-p0-storage-engine-architecture.md)) |
| `DIFF-28` | `ALTER TABLE empty_t ADD COLUMN nn INT NOT NULL`; same on non-empty table | Succeeds on empty table; fails `23502` on non-empty table | Fails `42P16` unconditionally (even when table is empty) | Migrations adding `NOT NULL` columns without `DEFAULT` to empty tables fail; non-empty SQLSTATE differs | Pending (`ISS-208r`) |
| `DIFF-29` | `UPDATE k SET a = j.a::int WHERE id = 1` (`j JSON`) | `42P01` (PG has no JSON dot path) | `42601` (`table qualifier "j" does not match target table`), even though `SELECT j.a` / `WHERE` accept it | Inconsistent support for RizzDB's Layer-1 JSON dot-path syntax in `UPDATE SET` | `close` (`ISS-y4y6`) |
| `DIFF-30` | `SELECT pg_typeof(i) FROM t` | Returns `regtype` (`'integer'`) | Fails `42601` (`could not determine the type of function PG_TYPEOF`) | Diagnostic/test queries using `pg_typeof` fail | Pending (`ISS-208r`) |

### 7.6 Transactions, Isolation & Session GUCs

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref |
| --- | --- | --- | --- | --- | --- |
| `DIFF-31` | `SHOW transaction_isolation`; `BEGIN ISOLATION LEVEL READ COMMITTED` / `SERIALIZABLE`; `BEGIN READ ONLY` | Defaults to `read committed`; supports `READ COMMITTED`, `REPEATABLE READ`, `SERIALIZABLE`, `READ ONLY` | Defaults to `repeatable read` (Snapshot Isolation); rejects other isolation levels & `READ ONLY` with `0A000` (startup/`SET` enforcement tracked in `ISS-dgmp`, `MS-0024`) | Clients explicitly requesting `READ COMMITTED`, `SERIALIZABLE`, or `READ ONLY` get `0A000`; `G2-item`/`G2` write skew is the documented SI boundary | `keep` ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md), `ISS-dgmp`) |
| `DIFF-32` | `SET work_mem = '64MB'`; `SET totally_nonexistent_guc = '1'` | Accepts valid PG GUCs; fails unknown GUCs with `42704` | Pooler allowlist accepted as no-ops; all other GUCs (valid or bogus) fail with `0A000` | Valid PG session tuning GUCs outside the allowlist fail; bogus GUCs return `0A000` instead of `42704` | Pending (`ISS-208r`) |
| `DIFF-33` | Two concurrent autocommit `UPDATE`s on the same row | PG `READ COMMITTED` serializes via tuple lock + EvalPlanQual retry | RizzDB Snapshot Isolation raises `40001` (first-committer-wins) on concurrent write conflict unless `SELECT ... FOR UPDATE` is used | Apps migrating from PG `READ COMMITTED` must retry `40001` or lock with `FOR UPDATE` | `keep` ([ADR-0005](adr/0005-p0-storage-engine-architecture.md), [ADR-0082](adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)) |

### 7.7 Catalog Introspection (`pg_catalog` / `information_schema`)

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref |
| --- | --- | --- | --- | --- | --- |
| `DIFF-34` | `SELECT attname, atttypid FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum > 0` (`SMALLINT`/`INT`/`BIGINT`) | `atttypid` = `21`, `23`, `20` | `atttypid` = `20`, `20`, `20` (inconsistent with `information_schema.columns`, which reports `smallint`/`integer`/`bigint`) | `pg_catalog`-based ORMs (SQLAlchemy/Drizzle/sqlx) see every integer column as `bigint` in `pg_attribute` | Pending (`ISS-hn93` / `ISS-208r`) |
| `DIFF-35` | `SELECT relname, relkind FROM pg_class`; `SELECT oid, typname FROM pg_type` | Catalog column OIDs: `name` (`19`), `"char"` (`18`), `oid` (`26`), `int4` (`23`), `varchar` (`1043`) | Core wire OIDs: `text` (`25`), `int8` (`20`) | Values match; drivers reading binary catalog metadata see `text`/`int8` OIDs instead of `name`/`oid`/`int4` | Pending (`ISS-208r`, [ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md)) |

### 7.8 Wire Protocol (`Parse` / `Bind` / `Describe` / `Execute` / `COPY` / Timeouts)

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref |
| --- | --- | --- | --- | --- | --- |
| `DIFF-36` | Extended query: `Parse` + `Bind` + `Execute(0)` + `Execute(0)` + `Sync` | Second `Execute` returns `CommandComplete` (`SELECT 0`) | Second `Execute` fails `42601` (`portal "" does not exist`) and aborts open txn | Clients re-executing a completed portal get an error and aborted transaction | `close` (`ISS-neax`) |
| `DIFF-37` | Extended query: `Parse("s1", "SELECT 1")` then `Parse("s1", "SELECT 2")` | Fails `42P05` (`prepared statement "s1" already exists`) | Silently overwrites `"s1"` | Statement-name collisions go undetected | `close` (`ISS-neax`) |
| `DIFF-38` | Extended query: `Bind` with extra parameters (1 supplied for 0-param query) or invalid result format code on `Execute` | Fails `08P01` (`bind message supplies 1 parameters, but prepared statement "" requires 0`) | Accepts extra parameters silently | Protocol errors in drivers go undetected | `close` (`ISS-neax`) |
| `DIFF-39` | Extended query: `Parse`/`Bind`/`Execute` of `COPY t FROM STDIN` followed by `Sync` before `CopyData`/`CopyDone` | Ignores `Sync` until `CopyDone`/`CopyFail`; completes `COPY` cleanly | Fails `COPY` with `ErrorResponse` (or closes connection in some pipelines) | Pipelined extended-protocol `COPY FROM STDIN` fails | `close` (`ISS-neax`, `ISS-y4y6`) |
| `DIFF-40` | Extended `Parse` + `Describe`: `SELECT 1 UNION ALL SELECT $1` | Infers `$1` as `int4` (`23`) | Fails `42601` (`UNION types Int64 and Text cannot be matched`) | Parameterized `UNION` queries fail at `Parse`/`Describe` (`COALESCE`/`GREATEST`/`NULLIF` now infer correctly) | `close` (`ISS-yryk`) |
| `DIFF-41` | `statement_timeout` or `CancelRequest` firing while streaming `DataRow`s (`SELECT * FROM h a, h b`) | Sends `ErrorResponse` (`57014`) at frame boundary and keeps connection usable | Drops TCP connection (`server closed the connection unexpectedly`) | Poolers and clients lose the session on streaming query timeout/cancel | `close` (`ISS-9qex`) |

### 7.9 Stale Test Skip Annotations Identified for Cleanup (`ISS-208r`)

Auditing all 32 `tests/pg_regress/*.sql`, 8 `tests/pg_isolation/*.spec`, and
`scripts/verify-orm-compat.py` against current capabilities surfaced five stale annotations:

1. `tests/pg_regress/transactions.sql:7` (`non-goal:transactional-ddl`) — transactional DDL is now
   supported ([ADR-0060](adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)).
2. `tests/pg_isolation/delete-abort-savept.spec:4` (`non-goal:read-committed-row-locks` mentioning
   `SELECT ... FOR KEY SHARE / FOR UPDATE`) — row locks are now supported
   ([ADR-0082](adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)); only PG `READ COMMITTED`
   EvalPlanQual semantics remain a non-goal.
3. `tests/pg_regress/join.sql:6` (`non-goal:natural-using-join`) — `NATURAL JOIN` is supported
   (`ISS-tvpm`); only `JOIN ... USING` is unimplemented.
4. `tests/pg_regress/json.sql:5` (lists `json_build_object` as skipped non-goal) —
   `json_build_object` is supported.
5. `scripts/verify-orm-compat.py:190-191` (comment states `bare CAST AS NUMERIC uses default scale
   6`) — amended to scale 16 in [ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)
   (`ISS-jazp`).


