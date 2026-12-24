# PostgreSQL Clients & ORMs

`rizzdb-server` speaks the PostgreSQL v3.0 wire protocol (`Simple` and `Extended` query, binary and
text codecs, `COPY FROM STDIN`, `COPY TO STDOUT`, `CancelRequest`, and connection-pooler commands).

## Connecting

Use standard PostgreSQL connection strings and drivers:

- **CLI:** `psql "postgres://app:change-me@127.0.0.1:5432/rizzdb"` (`\dt`, `\d`, `\di`, `\dn`,
  `\copy`)
- **Python:** `psycopg` 3 (`psycopg_pool`, binary protocol, pipelining, `copy()`) and SQLAlchemy
  2.x ORM + `inspect()` reflection (`postgresql+psycopg://...`)
- **Node.js / TypeScript:** `pg` (`pg.Pool`) and Drizzle ORM
- **Rust:** `sqlx::PgPool` and `tokio-postgres`

### Python (`psycopg` 3)

```python
import psycopg

with psycopg.connect("postgres://app:change-me@127.0.0.1:5432/rizzdb") as conn:
    with conn.cursor() as cur:
        cur.execute("SELECT id, name FROM products WHERE category_id = %s LIMIT 10", (4,))
        print(cur.fetchall())
```

### Bulk import and export (`COPY`)

```sql
-- Fast atomic bulk import (text or CSV; evaluates per-row defaults and sequences)
COPY products (id, name, category_id, brand, price_cents, specs)
FROM STDIN WITH (FORMAT csv, HEADER true);

-- Streaming export (table or arbitrary SELECT query)
COPY (SELECT id, name, price_cents FROM products WHERE category_id = 4 ORDER BY id)
TO STDOUT WITH (FORMAT csv, HEADER true);
```

## Key Differences When Porting from PostgreSQL

RizzDB targets PostgreSQL compatibility for cloud applications and ORMs, with a few intentional
differences worth knowing up front:

- **Snapshot Isolation by default:** `SHOW transaction_isolation` reports `repeatable read`
  (Snapshot Isolation with First-Committer-Wins). Two concurrent transactions updating the same row
  without locking raise `40001` (`serialization_failure`) for the second committer. Either retry on
  `40001` or lock rows explicitly with `SELECT ... FOR UPDATE [NOWAIT | SKIP LOCKED]`. Requesting
  `READ COMMITTED`, `SERIALIZABLE`, or `READ ONLY` returns `0A000`.
- **15-minute read-write transaction limit:** Read-write transactions held open longer than 15
  minutes may be aborted so old versions can be garbage-collected (raising `40001`).
- **UTC-only `TimeZone`:** `TIMESTAMPTZ` operates strictly in UTC; setting a non-UTC `TimeZone`
  returns `0A000`.
- **Immutable primary keys:** Updating a `PRIMARY KEY` column in place returns `0A000` (delete and
  re-insert instead).
- **Strict write types:** `INSERT` and `UPDATE` reject implicit lossy casts (such as `1.5` into an
  `INT` column or `123` into a `TEXT` column) with `42804`; add an explicit cast where intended.
- **Deterministic UTF-8 ordering:** String comparisons always use UTF-8 byte order (matching
  PostgreSQL's `C` locale).

For the full matrix of supported features, intentional differences, unsupported constructs, and
`SQLSTATE` codes, see [PostgreSQL Compatibility](../reference/postgresql-compatibility.md).
