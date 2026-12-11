---
id: ISS-e62k
title: "PostgreSQL COPY FROM STDIN bulk ingest over pgwire"
status: done
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-e62k — PostgreSQL COPY FROM STDIN bulk ingest over pgwire

## Goal

In the PostgreSQL + extensions benchmark (`ISS-pntd`, [pg-extensions-eval.md](../experiments/pg-extensions-eval.md)),
loading 400k rows over `pgwire` took `5.91 s` in RizzDB (500-row `INSERT` batches) vs.
`1.21–1.43 s` in PostgreSQL (`COPY ... FROM STDIN`).

Implement PostgreSQL v3 `CopyInResponse` / `CopyData` / `CopyDone` / `CopyFail` protocol support
in `rizzdb-server` for `COPY <table> [(cols)] FROM STDIN [WITH (FORMAT text|csv, ...)]`, wired
into RizzDB's direct-run `bulk_load` / batched ingest path and verified with `psycopg` v3 `copy()`
and `psql \copy`.

## Behavior

- **Fallible streaming bulk-load API (`rizzdb-txn`):**
  - Add `EngineInner::can_direct_bulk_load(&self, table: TableId) -> bool` and `EngineInner::bulk_load_try_with_mode(&self, table: TableId, rows: impl IntoIterator<Item = Result<Row>>, mode: BulkLoadMode) -> Result<BulkLoadReport>`, delegating `bulk_load_with_mode` to `rows.into_iter().map(Ok)`. Any error yielded by the iterator aborts staging before manifest installation and retires temporary run files cleanly (`ADR-0051`).
- **SQL syntax & validation (`rizzdb-server/src/copy.rs`):**
  - Parse `COPY [public.]<table> [(col1, col2, ...)] FROM STDIN [ [WITH] (options...) | [FORMAT text|csv] [CSV] [DELIMITER 'c'] [NULL 's'] [HEADER [true|false|on|off]] [QUOTE 'c'] [ESCAPE 'c'] ]` over both Simple Query (`Q`) and Extended Query (`Parse`/`Bind`/`Execute`).
  - Reject `COPY ... TO ...`, `COPY ... FROM '<file>'`, and `FORMAT binary` with SQLSTATE `0A000` (`Error::Unsupported`).
  - Validate table existence (`42P01`), duplicate or unknown column names (`42703`/`42601`), option syntax, and aborted-transaction state (`25P02`) before emitting `CopyInResponse`.
- **PostgreSQL v3.0 COPY-IN wire protocol (`rizzdb-server/src/wire.rs`, `copy.rs`, `protocol.rs`):**
  - Send `CopyInResponse ('G')` (overall format `0`, `num_cols` text column formats) and flush immediately.
  - Incrementally parse `CopyData ('d')` chunks across arbitrary chunk boundaries (supporting PostgreSQL `text` backslash escapes `\\`/`\t`/`\n`/`\r`/`\b`/`\f`/`\v`/`\xHH`/`\NNN`, `\.` EOF sentinel, custom `DELIMITER`/`NULL`/`HEADER`, and `csv` quoted fields with embedded delimiters/newlines and `QUOTE`/`ESCAPE` handling) into typed `Row` values (`Int64`, `Float64` finite check, `Bool`, `Text`, `Decimal`, `Date`, `Timestamp`, `Json`, `Bytes` `\x...` hex).
  - Unspecified columns inherit their table-definition defaults (or `Value::Null` for dropped columns).
  - **Ingest & atomicity:**
    - Autocommit on an eligible empty unindexed LSM/column table streams rows directly through `Engine::bulk_load_try_with_mode(..., BulkLoadMode::BestEffort)` into parallel direct runs (`ADR-0051`).
    - Autocommit on non-empty, indexed, or in-memory tables inserts all rows into a single atomic `OwnedTxn` and commits on `CopyDone`.
    - Inside an explicit `BEGIN` transaction, wraps inserts in a `TxnSavepoint` so any mid-COPY error or `CopyFail` rolls back the COPY cleanly and aborts the transaction block (`25P02`).
  - **Protocol synchronization on errors:** on `CopyFail ('f')`, parse/type/constraint error, or mid-COPY abort, drain remaining incoming `CopyData` frames until `CopyDone ('c')` or `CopyFail ('f')` before emitting `ErrorResponse`, keeping the connection synchronized.
  - On `CopyDone ('c')` with zero errors, emit `CommandComplete("COPY <N>")`.

## Tests

- Unit & wire integration tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs`:
  - `COPY FROM STDIN` in `text` mode (escapes, `\N` NULLs, `\.` sentinel, column subset with defaults, multi-chunk split mid-line, `Decimal`/`Bool`/`Bytes`/`Json`) and `csv` mode (`HEADER`, custom `DELIMITER`/`NULL`/`QUOTE`/`ESCAPE`, embedded commas/quotes/newlines, quoted empty string `""` vs unquoted NULL).
  - Atomicity & error-draining tests: mid-stream bad row, duplicate PK, `CopyFail ('f')`, inside `BEGIN` + `ROLLBACK` / `COMMIT`, ensuring 0 partial rows committed and subsequent queries on the same connection succeed cleanly.
  - Unsupported forms (`COPY ... TO STDOUT`, `FORMAT binary`, `FROM '/tmp/x'`) return clean `0A000`.
- Real driver E2E in `scripts/test-pg-drivers.py`: `psycopg` v3 `cur.copy("COPY ... FROM STDIN")` (text + CSV) and `psql \copy` E2E verification.
- Benchmark per `MS-0020` Protocol: local release comparison of 400k-row `COPY FROM STDIN` vs 500-row `INSERT` batches against `rizzdb-server` (3 runs, median elapsed time; target `>= 2×` speedup).

## Outcome

Delivered as specified:

- Added `EngineInner::can_direct_bulk_load` and fallible streaming `EngineInner::bulk_load_try_with_mode` (`rizzdb-txn`) so streaming `COPY` errors abort staging cleanly before manifest installation (`ADR-0051`).
- Implemented PostgreSQL v3.0 `CopyInResponse ('G')` / `CopyData ('d')` / `CopyDone ('c')` / `CopyFail ('f')` in `crates/rizzdb-server/src/copy.rs` and `wire.rs` for `COPY [public.]<table> [(cols)] FROM STDIN` (`FORMAT text` and `FORMAT csv`, `DELIMITER`, `NULL`, `HEADER`, `QUOTE`, `ESCAPE`, `ENCODING 'UTF8'`), with atomic `bulk_load_try_with_mode` on eligible empty unindexed LSM/column tables, single-`OwnedTxn` / `TxnSavepoint` atomicity on non-empty/indexed/in-txn tables, error-path `CopyData` draining to keep connections synchronized, and clean `0A000` errors on unsupported `COPY TO` / file / `FORMAT binary`.
- **400k-row benchmark (`MS-0020` Protocol — local release `rizzdb-server`, 5-column table, 3 runs, median):**
  - 500-row `INSERT` batches: `5.543 s` (`72,166 rows/s`, runs `[5.538, 5.602, 5.543]`)
  - `COPY FROM STDIN` (`text`): `0.876 s` (`456,480 rows/s`, runs `[0.919, 0.876, 0.875]`) — **6.33× speedup** (target `>= 2×`)
  - `COPY FROM STDIN` (`csv`): `0.864 s` (`463,001 rows/s`, runs `[0.931, 0.852, 0.864]`) — **6.42× speedup** (target `>= 2×`)
- Verified locally with `scripts/check-closeout.py --fast` (1,394/1,394 `[profile.ci]` tests passed, 0 slow), `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py` (shellcheck not run), and `scripts/test-pg-drivers.py` against release `rizzdb-server` (`psycopg` v3 `cur.copy()` text + CSV and `psql \copy` over TLS + SCRAM-SHA-256: PASS).
