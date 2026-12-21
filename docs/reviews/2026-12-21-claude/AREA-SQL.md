# SQL — SQL correctness (frontend, planner/optimizer, executor)

Reviewer area `SQL`. Method: black-box `psql` / `psycopg 3.3.10` / raw pgwire against
`target/release/rizzdb-server` (ports 55400–55402, default config plus variants with
`--query-memory-limit-mb 24/256/512`), PostgreSQL semantics as oracle (own knowledge + a SQLite
oracle for the common subset), targeted code reading for root causes. All reproducers and evidence
are in `docs/reviews/2026-12-21-claude/SQL-*`. Run a `.sql` reproducer with
`psql -h 127.0.0.1 -p <port> -U <user> -a -f <file>`; `.py` files take `--port` or have port 55400
and user `u` / password `pw` at the top.

Checked against `docs/postgresql-compatibility.md` (`DIFF-01`…`DIFF-41`) and `docs/issues/`; none of
the findings below is a documented difference or a tracked issue unless stated.

---

## Findings (most severe first)

### SQL-1 — P1 (P0 candidate: stored data invalid for its type, PRIMARY KEY/UNIQUE bypass) — `uuid` and array columns accept any text-typed expression without validation or normalization

**Status: CONFIRMED.** Evidence: `SQL-uuid-array-unvalidated-text.sql`, `.py`, `.txt`.

Only *bare string literals* (and COPY input) go through the type's input function. Any other
expression whose physical value is text — a text column in `INSERT … SELECT`, `'x' || 'y'`,
`upper(...)`, a `$1::text` parameter, `UPDATE … SET col = <text expr>`, the result of `||` on
arrays — is stored verbatim into `uuid` and `T[]` columns.

Root cause:
- `crates/rizzdb-core/src/types.rs:2357` — `DataType::admits`:
  `(DataType::Text | DataType::Uuid | DataType::Array(_), Value::Text(_)) => true` (UUIDs and arrays
  are physically `Value::Text`).
- `crates/rizzdb-core/src/types.rs:4467-4470` — `Value::coerce_numeric_literal` returns the value
  unchanged when `target.admits(&self)`.
- `crates/rizzdb-exec/src/dml.rs:1165-1203` — INSERT/UPDATE assignment
  `Assign::Expr(e) => e.eval…().coerce_numeric_literal(dt)?`: no logical-type check.
- `crates/rizzdb-sql/src/bound.rs:751-786` — only literals are routed through
  `ty.parse_assignment_value`.
- Array `||` is not implemented as array concatenation at all: it falls back to text concatenation.

Minimal SQL and observed output:

```sql
CREATE TABLE uq (id uuid PRIMARY KEY, alt uuid UNIQUE, note text);
CREATE TABLE src (t text);
INSERT INTO src VALUES ('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'), ('definitely not a uuid');
INSERT INTO uq VALUES ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'canonical literal');
INSERT INTO uq SELECT t, t, 'dup' FROM src WHERE t LIKE 'A0%';      -- INSERT 0 1   (PG: 23505 duplicate key)
INSERT INTO uq SELECT t, NULL, 'garbage' FROM src WHERE t LIKE 'def%'; -- INSERT 0 1 (PG: 42804 / 22P02)
INSERT INTO uq VALUES ('x' || 'y', NULL, 'garbage via expression');  -- INSERT 0 1   (PG: 42804)
SELECT id, pg_typeof(id) FROM uq;
--  a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11 | uuid
--  A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11 | uuid     <- same UUID twice in a PRIMARY KEY and a UNIQUE column
--  definitely not a uuid                | uuid
--  xy                                   | uuid
SELECT count(*) FROM uq WHERE id = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11';   -- 1 (two rows hold that UUID)
```

Clients then fail to decode the column: psycopg raises `ValueError: Invalid UUID string` (text
format) / `Invalid UUID data` (binary format) on `SELECT id FROM uq`.

Arrays:

```sql
SELECT ARRAY[1,2] || 3, ARRAY[1,2] || ARRAY[3], pg_typeof(ARRAY[1,2] || 3);
--  {1,2}3 | {1,2}{3} | text                         (PG: {1,2,3} | {1,2,3} | integer[])
CREATE TABLE tags (id int PRIMARY KEY, xs int[], ts text[]);
INSERT INTO tags VALUES (1, '{1,2,3}', '{a,b}');
UPDATE tags SET xs = xs || 4, ts = ts || 'c' WHERE id = 1;   -- UPDATE 1; stores xs='{1,2,3}4', ts='{a,b}c'
INSERT INTO tags VALUES (3, ARRAY['x','y'], ARRAY[1,2]);     -- INSERT 0 1 (int[] now holds {x,y}; PG: 42804)
INSERT INTO tags VALUES (4, 'no' || 'array', NULL);          -- INSERT 0 1 (int[] holds 'noarray')
SELECT id FROM tags WHERE 4 = ANY(xs);
-- ERROR: invalid value: malformed array literal: "{1,2,3}4"   <- every later scan touching the row fails
```

Failure scenario: an application does the idiomatic PostgreSQL `UPDATE t SET tags = tags || 'new'`
(or `array_col || array_col`), or loads UUIDs from a staging text column with `INSERT … SELECT`.
The statements succeed; afterwards the table contains values that are not valid for their declared
type, uniqueness of a `uuid` key is silently violated (case variants / braces / un-hyphenated forms
are distinct keys, and `WHERE id = '<canonical>'` misses them), drivers crash on read, and any
`ANY`/`unnest`/`array_length` over the table errors until the bad rows are repaired by hand.
Other types were checked and are enforced correctly on the same paths (varchar(n), char(n),
numeric(p,s), smallint/int range, real, date, timestamp, bool, jsonb, bytea), and `COPY FROM`
validates and normalizes both uuid and arrays — the hole is specific to `Uuid`/`Array` in
expression assignment.

---

### SQL-2 — P1 — Set operations with different column counts are not rejected: silent column dropping / prefix comparison, and an executor panic

**Status: CONFIRMED.** Evidence: `SQL-setop-arity.sql`, `.txt` (includes the server-log panic).

Root cause: `crates/rizzdb-sql/src/ir.rs:2389-2476` binds UNION/INTERSECT/EXCEPT arms and unifies
the output schema by iterating over the **left** arm's columns only; there is no arity check (the
only "each UNION query must have the same number of columns" check is at `ir.rs:1936-1940`, for
recursive CTEs). When the left arm is wider, `crates/rizzdb-exec/src/select.rs:479` slices
`outputs[visible..]` out of range and panics.

```sql
SELECT 1 UNION SELECT 2, 3;                                  -- rows 1, 2          (PG: 42601 each UNION query must have the same number of columns)
SELECT id, a FROM so1 UNION ALL SELECT id, a, secret FROM so2;  -- 4 rows of (id, a); third column silently dropped
SELECT id, a FROM so1 INTERSECT SELECT id, a, secret FROM so2;  -- compares only the 2-column prefix
SELECT id, a FROM so1 EXCEPT SELECT * FROM so2;                  -- "works"; changes meaning when so2 gains a column
SELECT 1, 2 EXCEPT ALL SELECT 1, 2, 3;                           -- 0 rows
SELECT 1 AS a, 'x' AS b UNION SELECT 2;
-- ERROR: internal error during statement execution
-- server log: thread 'rizzdb-conn-19' panicked at crates/rizzdb-exec/src/select.rs:479:25:
--             range start index 2 out of range for slice of length 1
SELECT 1, 2 INTERSECT SELECT 1;                                  -- same panic
WITH c AS (SELECT 1, 2 UNION SELECT 3) SELECT * FROM c;          -- same panic
INSERT INTO so1 VALUES (5, 50), (6);                             -- INSERT 0 2, row (6, NULL)  (PG: 42601 VALUES lists must all be the same length)
```

Failure scenario: `SELECT … FROM a EXCEPT SELECT * FROM b` (a common "diff two tables" query) or a
`UNION ALL` of `SELECT *` arms keeps "working" after one table gets an extra column and returns
answers based on a column prefix — a silently wrong result where PostgreSQL would stop with an
error. The panic is caught per connection (the connection stays usable, the server stays up), so
this is a wrong-result + internal-error defect rather than a liveness one.

---

### SQL-3 — P1 — Views are re-parsed from SQL text on every reference with no dependency tracking: base-table DDL silently mislabels and re-types view columns

**Status: CONFIRMED.** Evidence: `SQL-view-stale-columns.sql`, `.txt`.

Root cause: `crates/rizzdb-sql/src/ir.rs:2668-2702` — `parse_select_only(&view.sql)` is re-bound at
each use; the column names stored at `CREATE VIEW` time are applied **positionally** only
`if !view.columns.is_empty() && view.columns.len() == cols.len()`. Nothing records which columns or
tables a view depends on, so `ALTER TABLE … DROP COLUMN` and `DROP TABLE` are allowed under a view.

```sql
CREATE TABLE vt (id int primary key, a int, b text);
INSERT INTO vt VALUES (1, 10, 'x'), (2, 20, 'y');
CREATE VIEW v1 AS SELECT * FROM vt;
ALTER TABLE vt ADD COLUMN c int DEFAULT 5;
SELECT * FROM v1;                       -- 4 columns id,a,b,c        (PG: still id,a,b — "*" is expanded at CREATE VIEW)
ALTER TABLE vt DROP COLUMN a;           -- ALTER TABLE               (PG: 2BP01 cannot drop column a … view v1 depends on it)
SELECT * FROM v1 ORDER BY id;
--  id | a | b
--   1 | x | 5                          <- header (id,a,b) over the data of (id,b,c)
SELECT a, pg_typeof(a), b, pg_typeof(b) FROM v1;   -- x | text | 5 | integer
SELECT sum(b) FROM v1;                  -- 10: "b" now sums column c
SELECT column_name, data_type FROM information_schema.columns WHERE table_name = 'v1';
--  id integer / a integer / b text     <- catalog disagrees with what the view returns
```

Also in the evidence file: a view with an explicit column list (`CREATE VIEW v3 (k, amount, label)
AS SELECT id, a, b …`) silently changes `amount` from `int` to `text` after the column is dropped
and re-added with another type; `DROP TABLE vt` succeeds with dependent views, and a later
unrelated `CREATE TABLE vt (...)` makes the old views answer from the new table.

Failure scenario: a reporting view over `SELECT *` keeps returning rows after a column is dropped,
but every column to the right of the dropped one is shifted under the wrong name and type — a
client summing `amount` gets another column's data without any error. PostgreSQL makes this state
unreachable (dependency error at DDL time).

---

### SQL-4 — P1 — `SET timezone` is accepted, echoed in `SHOW` and `ParameterStatus`, but never applied; drivers that trust it shift `timestamptz` values

**Status: CONFIRMED.** Evidence: `SQL-timezone-ignored.py`, `.txt`.

Root cause: `crates/rizzdb-server/src/protocol.rs:204-212` — the `"timezone" | "time zone"` arm only
stores `self.cur.time_zone` and returns a `("TimeZone", …)` ParameterStatus; no evaluation path reads
it (`current_setting('timezone')` still answers `UTC`). The compat doc is silent; other GUCs that
would change semantics are rejected with `0A000`, this one is not.

```
SET timezone = 'Europe/Prague'  -> SET
ParameterStatus TimeZone: Europe/Prague
SHOW timezone                   : Europe/Prague
current_setting('timezone')     : UTC
INSERT … VALUES (1, '2024-07-01 12:00:00')  and a naive datetime(2024,7,1,12,0) parameter into timestamptz
  server text  : 2024-07-01 12:00:00+00      (PG: 2024-07-01 12:00:00+02)
  psycopg reads: 2024-07-01 14:00 Europe/Prague   <- the 12:00 local time written comes back as 14:00
'2024-07-01 23:30:00+00'::timestamptz::date, extract(hour …) -> 2024-07-01, 23   (PG in Europe/Prague: 2024-07-02, 1)
```

Failure scenario: any ORM/driver/pooler that sets the session time zone (Django `TIME_ZONE`,
`PGTZ`, JDBC default behaviour) gets `SET` success and a `TimeZone` ParameterStatus it trusts, so
zone-less inputs are interpreted as UTC instead of local time and every round trip of a local
timestamp is silently off by the zone offset; `::date`, `date_trunc('day', …)` and `extract(hour …)`
bucket in UTC. Either apply the setting or reject it like the other unsupported GUCs and document
"UTC only". (Also: startup `options=-c timezone=…` is ignored, and `SET statement_timeout` is
rejected as unsupported — the latter is at least honest.)

---

### SQL-5 — P1 — Over pgwire every `INSERT`/`UPDATE`/`DELETE` statement (and the whole explicit-transaction write set) is capped at 16 MiB: "transaction too large" (contradicts ADR-0081 and MS-0039 exit criterion 2 "MET")

**Status: CONFIRMED.** Evidence: `SQL-dml-16mib-statement-cap.sql`, `.txt`. (Borders the
transaction reviewer's area — reported here because it surfaced as a SQL DML failure.)

Root cause: the SQL layer wraps each DML statement in a statement-level savepoint
(`crates/rizzdb-query/src/sql/ddl.rs:17-31` `with_stmt_savepoint`, used at `ddl.rs:411-415`), and the
transaction layer disables write-set spilling whenever a savepoint exists:
- `crates/rizzdb-txn/src/txn/mod.rs:815` — `maybe_spill_before`:
  `if self.has_staged_ddl() || !self.savepoints.is_empty() { return Ok(()); }`
- `crates/rizzdb-txn/src/txn/write.rs:88-92` — `check_write_budget`:
  `if (self.has_staged_ddl() || !self.savepoints.is_empty()) && next_mem > MAX_RECORD { return Err(TransactionTooLarge) }`

ADR-0081 says "A savepoint is a sequence number in the write set" and that `TransactionTooLarge`
"remains for [one mutation larger than a chunk] and for a configured `max_transaction_bytes`".
MS-0039 criterion 2 ("A 10M-row `UPDATE` and a 10M-row `INSERT ... SELECT` commit within the memory
budget") is marked **MET**, but its benchmark (`crates/rizzdb-bench/src/chunked_dml.rs:120-160`)
drives the embedded `Database::execute` autocommit path, which does not take the statement
savepoint; the server path was not measured.

```sql
INSERT INTO cap_src SELECT g, g % 1000, repeat('p', 40) || g::text FROM generate_series(1, 500000) g;
-- ERROR:  transaction too large: 16777252 bytes            (SQLSTATE 54000)
-- (4 x 100k-row inserts work)
INSERT INTO cap_dst SELECT * FROM cap_src;                    -- 400k rows of ~66 bytes: same error
UPDATE cap_src SET pad = pad || repeat('z', 60);              -- same error (16777228 bytes)
BEGIN;
INSERT INTO cap_dst SELECT * FROM cap_src WHERE id <= 200000; -- INSERT 0 200000
INSERT INTO cap_dst SELECT * FROM cap_src WHERE id > 200000;  -- ERROR: transaction too large (per-transaction, not per-statement)
```

Reproduced on the default configuration and with `--query-memory-limit-mb 256` and `512`, simple
and extended protocol. Failure scenario: any bulk `INSERT … SELECT`, backfill `UPDATE`, or purge
`DELETE` touching more than ~16 MiB of row data cannot be run through the server at all (the user
must hand-chunk it), while the docs and milestone record say 10M-row statements are supported. The
failure is clean (statement rolled back, no corruption).

---

### SQL-6 — P2 — Documentation claims the code does not honour

**Status: CONFIRMED.** Evidence: `SQL-lateral-srf-claim.sql/.txt`, `SQL-misc-p2.sql/.txt` block (d).

1. `docs/postgresql-compatibility.md:41` lists "`unnest`, `generate_subscripts`, `LATERAL` SRF
   joins" as **Supported**. No FROM-clause SRF may reference a preceding FROM item:
   `SELECT a.id, x FROM lat_ar a, unnest(a.xs) AS x` / `…, LATERAL unnest(a.xs)` /
   `CROSS JOIN LATERAL unnest(a.xs)` / `LEFT JOIN LATERAL unnest(a.xs) x ON true` /
   `…, generate_series(1, a.id) g` / `…, generate_subscripts(a.xs, 1) s` all fail with
   `ERROR: unknown column "a.xs"`. Only target-list SRFs and constant-argument FROM SRFs work
   (that is all `tests/pg_regress/arrays.sql:85-97` pins).
2. `docs/user-guide.md:130-137` (the copy-paste "Bitmap & Facet Indexes" example) and
   `docs/postgresql-compatibility.md:80` (`USING BITMAP (col, num BANDS (...), json_col.path)`)
   document a JSON-path member in a bitmap index. Running the user-guide example verbatim gives
   `ERROR: invalid query: expected RParen, found Some(Dot)`
   (`crates/rizzdb-sql/src/parser.rs:2527-2575` only accepts identifiers). The form that exists is a
   separate single-column `USING BITMAP (json_col)` index (ADR-0049); that path
   (`JsonBitmapScan`) returned correct results in my differential check.

---

### SQL-7 — P2 — `ALTER TABLE … ADD COLUMN x serial` silently creates a plain nullable integer

**Status: CONFIRMED.** Evidence: `SQL-misc-p2.sql/.txt` block (a).
`crates/rizzdb-sql/src/parser.rs:2903-2940` (`parse_alter` ADD COLUMN) takes the type through
`parse_column_data_type_with_bound()`, which maps `SERIAL` to an integer but creates no sequence,
default, or NOT NULL. Existing rows and all new rows get `NULL` (PG: backfills 1..n and
auto-increments). Other unsupported ADD COLUMN forms (GENERATED, non-literal DEFAULT, CHECK, UNIQUE)
error cleanly; this one should too.

### SQL-8 — P2 — Postfix `ISNULL` / `NOTNULL` are parsed as column aliases in the select list

**Status: CONFIRMED.** Evidence: `SQL-misc-p2.sql/.txt` block (b).
`SELECT 1 ISNULL, 1 NOTNULL;` returns columns named `isnull`/`notnull` with value `1`, `1`
(PG: `f`, `t`). In `WHERE` the same operators are a parse error, so only the select-list form is
silently wrong.

### SQL-9 — P2 — NUMERIC result scale accumulates until small values overflow

**Status: CONFIRMED.** Evidence: `SQL-misc-p2.sql/.txt` block (c).
`SELECT (10.0/4) * (10.0/4) * (10.0/4);` → `ERROR: numeric overflow` (PG: `15.625…`);
`avg(x)*avg(x)*avg(x)` and `1.5::numeric(38,20) * 1.5::numeric(38,20)` likewise. Division yields
scale 16, multiplication adds scales (48 > 38) and the result is rejected instead of being rounded
to the representable scale. `DIFF-03`/`DIFF-04` document the 38-digit limit, so this is a harsh but
arguably documented consequence; it is worth a sentence in the doc or a scale clamp on `*`,
because three chained averages are an ordinary analytic expression.

### SQL-10 — P2 — Smaller semantic differences not in the compat catalogue

**Status: CONFIRMED** (each one observed; `SQL-misc-p2.sql/.txt` blocks (e)–(i) for the first five).

- `float8` text output never uses exponent notation: `1e21::float8` → `1000000000000000000000`,
  `1e-320::float8` → a 322-character string (PG: `1e+21`, `1e-320`). Values round-trip.
  `1e-400::float8` → `0` (PG raises out-of-range).
- `now()` / `current_timestamp` are typed `timestamp without time zone` (PG: `timestamptz`).
- `uuid_col = text_col` compares raw text (case-sensitive) instead of raising "operator does not
  exist: uuid = text"; with `text_col::uuid` the comparison is correct.
- `DROP TABLE … CASCADE` and `TRUNCATE … CASCADE` are parsed, then fail with a misleading
  foreign-key-violation error instead of cascading or `0A000`.
- `WITH RECURSIVE r AS (… UNION ALL …) SELECT … FROM r LIMIT 5` over a non-terminating recursion is
  not evaluated lazily: it runs until the statement timeout (PG returns 5 rows). Clean error.
- `ARRAY[1,'x']` yields `text[] {1,x}` (PG: 22P02); `ARRAY(SELECT array_col …)` yields
  `{"{1,2,3}"}` (PG: 2-D array).
- FTS over a JSON column does not index strings inside JSON arrays (`{"color":["red"]}` is not found
  by `fts_match('red')`, `{"color":"red"}` is). Possibly intended; not stated in the guide.
- Uncorrelated `IN (subquery)` / `NOT IN (subquery)` materialization cannot spill: with a 24 MB query
  limit a 1.2M-row subquery fails with `53200` while the equivalent `EXISTS` / hash join spills and
  succeeds.

### SQL-11 — P2 — Undocumented parser gaps (clean errors, no wrong results)

**Status: CONFIRMED** (each produces a parse/unsupported error where PostgreSQL accepts the
statement). Listed because the product claims PG compatibility and these are common in
ORM-generated or hand-written SQL; none is in `docs/postgresql-compatibility.md`:

- Boolean tests applied to a comparison: `a = b IS NULL`, `2 > 1 IS TRUE`, `x BETWEEN 1 AND 2 = true`,
  `x IN (..) = true`, `x LIKE 'a%' = true`, `1 IS NOT NULL = true`.
- Lexer: unary `+`, `.5` literals, `$$dollar quoting$$`, adjacent-string-literal continuation,
  `U&'…'`, the `^` operator, a quoted alias without `AS` (`SELECT 3 "b c"`).
- `FETCH FIRST n ROWS ONLY`, parenthesized joins `(a JOIN b ON …) JOIN c`, `> ALL (subquery)` (only
  `= ANY` / `<> ALL` forms), aggregates over outer columns in a correlated subquery, data-modifying
  CTEs, `LATERAL (SELECT …)` (planned, ISS-0023), `GROUP BY` primary-key functional dependency.
- Dates: date-only / seconds-less timestamp strings in INSERT (`'2024-01-03 10:00'`),
  `TIMESTAMP '2024-01-01'`, 7+ fractional digits, `24:00:00`, `date ± integer`, `date - date`,
  `timestamp - timestamp`.
- DML/DDL: `INSERT … SELECT` supplying fewer columns than the table without a column list,
  `TRUNCATE a, b`, `ALTER TABLE … DROP COLUMN IF EXISTS`, `PREPARE` / `EXECUTE` SQL statements,
  `SET statement_timeout`.

---

## What looked solid

- **Optimizer equivalence** — `SQL-diff-harness.py`: 7,500 random single-table queries (range and
  boundary predicates, BETWEEN, IN, LIKE prefix, OR across indexed columns, NULLable columns,
  coerced comparisons such as `int = 1.5` / `int = '7'`, NaN/Infinity, DESC composite indexes,
  ORDER BY/LIMIT/OFFSET with ties, MIN/MAX pushdown, GROUP BY, DISTINCT) across row/column layouts
  with and without ordered + bitmap indexes, on memtable and checkpointed data with later
  updates/deletes: **0 mismatches**. A separate bitmap + JSON-bitmap check (300 predicates × 4
  query shapes × 4 data phases) also had 0 mismatches.
- **Joins / subqueries / aggregates / set ops** — `SQL-sqlite-oracle-fuzz.py`: 8,000 random
  multi-table queries (inner/left/cross joins with extra ON predicates, correlated and
  uncorrelated IN / NOT IN / EXISTS / scalar-aggregate subqueries, GROUP BY + HAVING,
  UNION/INTERSECT/EXCEPT, DISTINCT) against a SQLite oracle, ~16,000 comparisons on row and
  column/indexed copies: **0 mismatches**, no internal errors.
- **NULL / three-valued logic**, outer-join ON-vs-WHERE semantics, nullable-side filters, semi/anti
  joins with NULLs, scalar subquery cardinality error (21000): all as PostgreSQL.
- **Arithmetic and casts**: checked overflow on all integer ops, division/modulo signs, SUM/AVG
  widening per DIFF-11/12, numeric rounding, float→int rounding, NaN ordering/grouping, date and
  timestamp validation, text→number cast strictness.
- **Windows and aggregates**: ranking functions, lag/lead, first/last/nth_value, ntile, default
  RANGE frame with peers, ROWS/RANGE/GROUPS frames, FILTER, DISTINCT aggregates, ordered
  `array_agg`/`string_agg`, windows over aggregates.
- **DML**: `SET a = b, b = a`, Halloween protection (INSERT…SELECT / UPDATE / DELETE on the same
  table, with and without indexes), statement-level atomicity inside explicit transactions,
  savepoints, ON CONFLICT (including the 21000 "second time" error), RETURNING, CHECK with NULL, FK
  CASCADE / SET NULL / RESTRICT / self-reference, sequences and identity.
- **Plan cache / DDL**: extended-protocol prepared statements across ADD/DROP/RENAME COLUMN,
  DROP + recreate with other types, index drop, `search_path` change, CREATE OR REPLACE VIEW,
  transactional DDL rollback — always re-planned; a stale Describe gets
  `0A000 cached plan must not change result type` as in PostgreSQL. No stale-plan defect found.
- **Resource bounds**: depth/size limits on expressions, joins, CTEs, identifiers; regex engine is
  linear-time; `repeat`, `generate_series`, cross joins, sorts, windows, infinite recursion, NUL /
  invalid UTF-8 all end in clean limit / memory (53200) / timeout (57014) errors; the server never
  died and RSS stayed near the configured query limit.
- **Spill correctness** under a 24 MB limit (`SQL-spill-join-check.py`): hash joins of all four
  kinds, semi/anti joins, GROUP BY, DISTINCT, sort + LIMIT/OFFSET over 1.2M-row inputs matched
  independently computed expectations.

Fuzz run parameters and outcomes: `docs/reviews/2026-12-21-claude/SQL-fuzz-results.txt`.

## What I covered

`crates/rizzdb-sql` (lexer/parser/binder behaviour black-box, code read around set ops, views,
ALTER, literal typing), `crates/rizzdb-exec` (black-box differential over access paths, joins,
aggregates, windows, DML; code read at assignment coercion and set-op execution),
`crates/rizzdb-query` (statement dispatch, statement savepoints, views, sequences, DDL), plus the
pgwire session-GUC handling where it changes SQL semantics.

## What I did not cover

- No PostgreSQL server was available: oracle = my PG knowledge + SQLite for the shared subset, so
  subtle PG-specific formatting differences may have been missed.
- Concurrency/isolation of DML (other reviewer's area), crash recovery of any of the above.
- `pg_catalog` / `information_schema` fidelity beyond the view check; `EXPLAIN ANALYZE` accuracy;
  COPY options beyond a validation check; FTS ranking (`bm25()`) correctness — only match-set sanity.
- The lookup-join path was only exercised through the fuzzers on small tables and a hand-written
  50k-row probe (plans chosen were hash joins); cost-model decisions on large data were not studied.
- Window `EXCLUDE`, ordered-set aggregates in `WITHIN GROUP` form, ROLLUP/CUBE, stddev/variance are
  unsupported (clean errors) and therefore untested.
- No throwaway Rust tests were written; every finding is reproduced through the server binary.
