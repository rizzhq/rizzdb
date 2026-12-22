# RizzDB User Guide

This guide covers running `rizzdb-server`, connecting with PostgreSQL clients and ORMs, designing
schemas with RizzDB's storage layouts and indexes, operating backups and integrity verification,
and embedding `rizzdb` directly in Rust.

For the exact SQL and PostgreSQL v3.0 wire compatibility matrix (including documented behavioural
differences), see the [PostgreSQL Compatibility & SQL Matrix](postgresql-compatibility.md).

---

## 1. Running `rizzdb-server`

Build and run the standalone PostgreSQL-wire server:

```bash
# In-memory server on 127.0.0.1:5432 (great for local tests)
cargo run --release --bin rizzdb-server

# Persistent database on disk with SCRAM-SHA-256 authentication
export RIZZDB_PASSWORD="change-me"
cargo run --release --bin rizzdb-server -- \
  --data ./data \
  --listen 127.0.0.1:5432 \
  --user app \
  --metrics-listen 127.0.0.1:9090
```

### Server CLI Flags

| Flag | Default | Purpose |
| --- | --- | --- |
| `--data <dir>` | *(in-memory)* | Database directory (opened if present, created if empty). |
| `--listen <addr>` | `127.0.0.1:5432` | TCP bind address for PostgreSQL v3.0 wire connections. |
| `--storage row\|column` | `row` | Default physical layout for `CREATE TABLE` when `WITH (storage = ...)` is omitted. |
| `--user <name>` | *(any user)* | Required PostgreSQL username (requires `--password-file`, `--password`, or `RIZZDB_PASSWORD`). |
| `--password-file <path>` | *(env `RIZZDB_PASSWORD`)* | Read auth password from file (preferred over `--password` so secrets stay out of `ps`). |
| `--auth-method scram\|cleartext` | `scram` | Wire authentication method (`scram-sha-256` by default). |
| `--tls-cert <pem>` / `--tls-key <pem>` | *(disabled)* | Enable TLS (`SSLRequest`) using `rustls`. |
| `--require-tls` | `false` | Reject non-TLS connections (requires `--tls-cert` and `--tls-key`). |
| `--max-connections <n>` | `128` | Maximum concurrent authenticated connections. |
| `--max-pre-auth-connections <n>` | `32` | Cap on concurrent unauthenticated handshakes. |
| `--connection-timeout-secs <n>` | `3600` | Maximum connection lifetime / idle timeout. |
| `--idle-in-txn-timeout-secs <n>` | `300` | Roll back transactions left idle in `BEGIN` so MVCC snapshot pins are released. |
| `--statement-timeout-secs <n>` | `30` | Cooperative per-statement execution deadline (`57014` on timeout). |
| `--query-memory-limit-mb <n>` | `256` | Shared `QueryMemoryPool` cap across active queries. |
| `--metrics-listen <addr>` | *(disabled)* | Serve Prometheus metrics on `http://<addr>/metrics`. |
| `--allow-maintenance` | `false` | Allow SQL `CHECKPOINT`, `COMPACT`, and `VERIFY DATABASE` over `pgwire`. |
| `--backup-root <dir>` | *(disabled)* | Root directory confining SQL `BACKUP TO '<name>'` targets (blocks path traversal). |
| `--scrub-interval-secs <n>` | *(disabled)* | Enable background checksum scrubbing at the given interval. |
| `--scrub-bytes-per-sec <n>` | *(default rate)* | I/O rate limit for background checksum scrubbing. |

---

## 2. Connecting with PostgreSQL Clients & ORMs

`rizzdb-server` speaks PostgreSQL v3.0 (`Simple` and `Extended` query, binary and text codecs,
`COPY FROM STDIN`, `COPY TO STDOUT`, `CancelRequest`, and pooler session commands).

```bash
psql "postgres://app:change-me@127.0.0.1:5432/rizzdb"
```

Verified drivers and ORMs:

- **Python:** `psycopg` 3 (+ `psycopg_pool`, binary protocol, pipelining, `copy()`), SQLAlchemy
  2.x ORM and `inspect()` reflection (`postgresql+psycopg://...`).
- **Node.js / TypeScript:** `pg` (`pg.Pool`) and Drizzle ORM.
- **Rust:** `sqlx::PgPool` and `tokio-postgres`.
- **CLI:** `psql` (`\dt`, `\d`, `\di`, `\dn`, `\copy`).

### Transaction & Isolation Behaviour to Know

- RizzDB runs **Snapshot Isolation** (`SHOW transaction_isolation` reports `repeatable read`) with
  **First-Committer-Wins** conflict detection.
- Two concurrent transactions updating the same row without locking will raise `40001`
  (`serialization_failure`) for the second committer. Either retry on `40001` or acquire a row
  lock with `SELECT ... FOR UPDATE [NOWAIT | SKIP LOCKED]`.
- `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`, `ROLLBACK TO SAVEPOINT`, and
  transactional DDL (including interleaved DDL + DML) are supported.
- **Read-write transaction age limit:** Read-write transactions have a default 15-minute snapshot
  pin limit (`PinPolicy::read_write_limit`); transactions held open past 15 minutes may be revoked
  for GC and fail with `SnapshotTooOld` (`40001`).
- **UTC-only `TimeZone`:** `TIMESTAMPTZ` values operate strictly in UTC; setting a non-UTC
  `TimeZone` (via `SET TIME ZONE` or startup parameter) fails with `0A000`.

---

## 3. Storage Layouts, Indexes, Search & JSON

RizzDB uses standard PostgreSQL syntax for application SQL and adds a small set of non-conflicting
extensions for HTAP storage, faceted filtering, and full-text search.

### Choosing `row` vs. `column` Storage

Choose one authoritative storage layout per table at `CREATE TABLE` — data is stored once with no
secondary copy or CDC lag:

```sql
-- Row-primary (default): best for point lookups, wide-row updates, and OLTP tables
CREATE TABLE orders (
    id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    customer_id UUID NOT NULL DEFAULT gen_random_uuid(),
    created_at TIMESTAMPTZ NOT NULL,
    total NUMERIC(12, 2) NOT NULL
) WITH (storage = 'row');

-- Column-primary: best for analytical scans, rollups, facets, and time-series tables
CREATE TABLE products (
    id INT PRIMARY KEY,
    name TEXT NOT NULL,
    category_id INT NOT NULL,
    brand TEXT NOT NULL,
    price_cents INT NOT NULL,
    specs JSONB NOT NULL
) WITH (storage = 'column');
```

### Ordered Indexes

Accelerate equality prefixes, range scans, `IN` lists, `UNIQUE` constraints, and `ORDER BY ...
LIMIT` Top-N pushdown:

```sql
CREATE INDEX idx_products_cat_price
    ON products USING ORDERED (category_id ASC, price_cents DESC, id ASC);
```

### Bitmap & Facet Indexes

Accelerate disjunctive multi-attribute filters (`AND`/`OR`), numeric range bands, and flattened
scalar `JSON`/`JSONB` paths (index a `JSON`/`JSONB` column directly with a dedicated `USING BITMAP`
index):

```sql
CREATE INDEX idx_products_facets
    ON products USING BITMAP (
        category_id,
        brand,
        price_cents BANDS (2000, 5000, 10000, 20000)
    );

CREATE INDEX idx_products_specs_facets
    ON products USING BITMAP (specs);
```

### Full-Text Search (BM25)

Create a disk-backed Block-Max WAND full-text index over `TEXT` and `JSON` columns (the first
listed column receives a 2× title boost) and query it transactionally in the same MVCC snapshot:

```sql
CREATE INDEX idx_products_fts
    ON products USING FULLTEXT (name, brand, specs);

SELECT id, name, bm25() AS score
FROM products
WHERE fts_match('oled ultrabook')
  AND category_id = 4
ORDER BY bm25() DESC
LIMIT 20;
```

Supported query features: multi-term BM25 ranking, `"exact phrase"` matching, edit-distance-1 typo
fallback, and `MATCH (col) AGAINST ('...')` syntax alongside `fts_match('...')`.

### Semi-Structured `JSON` / `JSONB`

- Standard PostgreSQL operators `->` and `->>` (including negative array indexes) work in
  `SELECT`, `WHERE`, `GROUP BY`, `ORDER BY`, `UPDATE SET`, and `RETURNING`.
- Column-primary tables automatically shred hot JSON paths into typed subcolumns with per-path
  zone maps while preserving arbitrary residual fields losslessly.

### Bulk Loading & Exporting (`COPY`)

```sql
-- Fast bulk import (text or CSV; evaluates per-row defaults & sequences atomically)
COPY products (id, name, category_id, brand, price_cents, specs)
FROM STDIN WITH (FORMAT csv, HEADER true);

-- Streaming export (table or arbitrary SELECT query, 64 KiB frames)
COPY (SELECT id, name, price_cents FROM products WHERE category_id = 4 ORDER BY id)
TO STDOUT WITH (FORMAT csv, HEADER true);
```

---

## 4. Maintenance, Backups & Integrity Verification

### Online Maintenance (`--allow-maintenance`)

When started with `--allow-maintenance`, operators can run maintenance SQL outside a transaction
block:

```sql
CHECKPOINT;              -- Flush dirty memtables and advance WAL truncation point
COMPACT TABLE products;  -- Trigger LSM compaction for a specific table
VERIFY DATABASE;         -- Online read-only checksum & cross-structure integrity check
```

### Online Backup (`--backup-root <dir>`)

Creates a consistent point-in-time snapshot copy without blocking normal reads or writes:

```sql
BACKUP TO 'snapshot-2026-12-21';
```

The destination is resolved strictly inside `--backup-root` and written with `MANIFEST-*` last so
an interrupted backup is never mistaken for a valid database directory.

### Offline CLI Verification & Background Scrubbing

Check a database directory offline (returns non-zero exit code if any corruption or orphan
inconsistency is found):

```bash
rizzdb-server verify --data ./data
rizzdb-server verify --data ./data --json
```

To detect latent storage bit-rot continuously while running, enable rate-limited background
scrubbing (`--scrub-interval-secs 3600 --scrub-bytes-per-sec 10485760`) and monitor
`rizzdb_scrub_*` metrics on `--metrics-listen`.

---

## 5. Embedded Rust API (`rizzdb`)

The `rizzdb` crate embeds the full transactional engine in-process with zero TLS/HTTP
dependencies — ideal for fast container-free integration tests or single-binary Rust services:

```rust
use rizzdb::{Database, DatabaseConfig};

fn main() -> rizzdb::Result<()> {
    // Use Database::in_memory()? for ephemeral tests, or open_or_create() for persistence.
    let db = Database::open_or_create("./data", DatabaseConfig::embedded())?;

    db.execute(
        "CREATE TABLE users (
            id INT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
            name TEXT NOT NULL
        )",
    )?;
    db.execute("INSERT INTO users (name) VALUES ('Alice'), ('Bob')")?;

    let rows = db.query("SELECT id, name FROM users ORDER BY id ASC")?;
    for i in 0..rows.len() {
        let row = rows.row(i);
        println!("{:?}: {:?}", row.get_i64("id")?, row.get_str("name")?);
    }

    db.close()?;
    Ok(())
}
```

Key `DatabaseConfig` knobs:

- `storage`: `StorageKind::Row` (default) or `StorageKind::Column`.
- `workers`: background maintenance worker threads (`0` disables background workers; `1` in
  `DatabaseConfig::embedded()`).
- `memory_budget` / `row_cache_bytes` / `query_memory_limit`: explicit memory ceilings.
- `statement_timeout`: cooperative per-statement deadline.
- `scrub`: opt-in `ScrubConfig` for background checksum verification.

For multi-statement transactions and prepared statements, open a session via `db.connect()`
(`Connection::begin`, `prepare`, `execute`, `query`) or bulk-load batches with `db.bulk_load(...)`.
