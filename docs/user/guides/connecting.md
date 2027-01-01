# Connecting to RizzDB

`rizzdb-server` speaks the PostgreSQL v3.0 wire protocol (`Simple` and `Extended` query, text and
binary codecs, `COPY FROM STDIN`, `COPY TO STDOUT`, `CancelRequest`, and pooler reset commands), so
applications connect with standard PostgreSQL drivers, ORMs, and CLI tools.

*(Running in-process from Rust tests or a single-binary Rust service? See
[Embedded Rust API](embedded-rust.md).)*

## Connection Strings, Authentication & TLS

Use standard PostgreSQL connection URIs:

```text
# Local development (server started without --user)
postgres://127.0.0.1:5432/rizzdb

# Authenticated session (SCRAM-SHA-256)
postgres://app:change-me@127.0.0.1:5432/rizzdb

# Production over TLS (SCRAM-SHA-256-PLUS channel binding)
postgres://app:change-me@db.example.com:5432/rizzdb?sslmode=verify-full
```

- **Authentication:** `rizzdb-server` uses `SCRAM-SHA-256` by default and automatically upgrades to
  `SCRAM-SHA-256-PLUS` (`tls-server-end-point` channel binding) over TLS.
- **Read-only connections:** When `--readonly-user` is configured on the server, connections using
  that principal are engine-enforced `READ ONLY` and cannot run writes or maintenance commands. See
  [Operating `rizzdb-server`](operating.md) for server-side TLS and user setup.

## CLI & SQL Tools

Connect interactively with `psql`:

```bash
psql "postgres://app:change-me@127.0.0.1:5432/rizzdb"
```

Standard catalog inspection commands (`\dt`, `\d products`, `\di`, `\dn`, `\copy`) and PostgreSQL
GUI or BI tools work over RizzDB's live `pg_catalog` and `information_schema` views.

## Drivers, ORMs & Migrations

Every driver and ORM below is verified continuously against `rizzdb-server` (see the full
[verified driver matrix](../reference/postgresql-compatibility.md#verified-drivers-orms--tools)).

### Python (`psycopg` 3, SQLAlchemy 2 & Alembic)

```python
from psycopg_pool import ConnectionPool

with ConnectionPool("postgres://app:change-me@127.0.0.1:5432/rizzdb", max_size=8) as pool:
    with pool.connection() as conn:
        rows = conn.execute(
            "SELECT id, name FROM products WHERE category_id = %s LIMIT 10",
            (4,),
        ).fetchall()
        print(rows)
```

- **SQLAlchemy 2.x:** connect with `postgresql+psycopg://app:change-me@127.0.0.1:5432/rizzdb`.
  Declarative ORM, `inspect()` reflection, `ON CONFLICT`, `RETURNING`, and nested `SAVEPOINT`s are
  supported.
- **Alembic migrations:** configure `version_table_pk=False` in `env.py` so `alembic_version`
  updates `version_num` without mutating a primary key (RizzDB primary keys are immutable):

```python
context.configure(connection=connection, target_metadata=target_metadata, version_table_pk=False)
```

### TypeScript / Node.js (`pg` & Drizzle ORM)

```ts
import { Pool } from "pg";
import { drizzle } from "drizzle-orm/node-postgres";

const pool = new Pool({
  connectionString: "postgres://app:change-me@127.0.0.1:5432/rizzdb",
  max: 8,
});

const { rows } = await pool.query(
  "SELECT id, name FROM products WHERE category_id = $1 LIMIT 10",
  [4],
);

// Optional: wrap the same pool with Drizzle ORM
const db = drizzle(pool);
```

### Go (`pgx/v5`)

```go
package main

import (
	"context"
	"fmt"
	"log"

	"github.com/jackc/pgx/v5/pgxpool"
)

func main() {
	ctx := context.Background()
	pool, err := pgxpool.New(ctx, "postgres://app:change-me@127.0.0.1:5432/rizzdb")
	if err != nil {
		log.Fatal(err)
	}
	defer pool.Close()

	rows, err := pool.Query(ctx, "SELECT id, name FROM products WHERE category_id = $1 LIMIT 10", 4)
	if err != nil {
		log.Fatal(err)
	}
	defer rows.Close()

	for rows.Next() {
		var id int32
		var name string
		if err := rows.Scan(&id, &name); err != nil {
			log.Fatal(err)
		}
		fmt.Println(id, name)
	}
}
```

- **Bulk loading with `pgx/v5`:** use `conn.PgConn().CopyFrom(ctx, reader, "COPY products FROM STDIN WITH (FORMAT csv)")`
  rather than `conn.CopyFrom(...)`, which sends PostgreSQL binary `COPY` format (unsupported,
  `0A000`).

### Rust (`sqlx` & `tokio-postgres`)

```rust
use sqlx::postgres::PgPoolOptions;

let pool = PgPoolOptions::new()
    .max_connections(8)
    .connect("postgres://app:change-me@127.0.0.1:5432/rizzdb")
    .await?;

let rows: Vec<(i32, String)> = sqlx::query_as(
    "SELECT id, name FROM products WHERE category_id = $1 LIMIT 10",
)
.bind(4_i32)
.fetch_all(&pool)
.await?;
```

`tokio-postgres` works over the same binary Extended Query protocol with `SCRAM-SHA-256` and TLS.

## Pooling, Transactions & Concurrency

- **Connection pools:** `rizzdb-server` supports `RESET ALL` and `DISCARD ALL`, so client pools
  (`psycopg_pool`, `pg.Pool`, `pgxpool`, `sqlx::PgPool`) reset session state cleanly between
  checkouts.
- **Snapshot Isolation by default:** `SHOW transaction_isolation` reports `repeatable read`
  (Snapshot Isolation with First-Committer-Wins). Two concurrent transactions updating the same row
  without locking raise `SQLSTATE 40001` (`serialization_failure`) for the second committer. Either
  lock hot rows explicitly (`SELECT ... FOR UPDATE [NOWAIT | SKIP LOCKED]`) or retry the
  transaction on `40001`:

```sql
BEGIN;
SELECT balance FROM accounts WHERE id = $1 FOR UPDATE;
UPDATE accounts SET balance = balance - $2 WHERE id = $1;
COMMIT;
```

- **Long-running read queries:** Run analytical or export queries inside `BEGIN READ ONLY` (or over
  a `--readonly-user` pool) so they never hold a read-write snapshot pin (read-write transactions
  default to a 15-minute pin limit).

## Bulk Import & Export (`COPY`)

Use `COPY` (`text` or `csv`) for fast, atomic bulk ingestion and streaming export:

```sql
-- Bulk import from client stdin (evaluates per-row defaults and sequences)
COPY products (id, name, category_id, brand, price_cents, specs)
FROM STDIN WITH (FORMAT csv, HEADER true);

-- Streaming export from a table or arbitrary SELECT query
COPY (SELECT id, name, price_cents FROM products WHERE category_id = 4 ORDER BY id)
TO STDOUT WITH (FORMAT csv, HEADER true);
```

`COPY BINARY`, `COPY ... PROGRAM`, and server-side file paths are unsupported (`0A000`); stream
from the client using `psql \copy`, `psycopg`'s `copy()`, or `pgx`'s `PgConn().CopyFrom`.

---

For the full SQL and wire compatibility matrix, behavioral differences when porting from
PostgreSQL (strict write casts, immutable primary keys, UTF-8 byte-order collation), and `SQLSTATE`
error codes, see [PostgreSQL Compatibility](../reference/postgresql-compatibility.md).
