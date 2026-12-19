---
id: ISS-n68q
title: "Test the SQLSTATEs named in docs/postgresql-compatibility.md against the server"
status: done
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-15
closed: 2026-12-19
---

# ISS-n68q — Test the SQLSTATEs named in docs/postgresql-compatibility.md against the server

## Goal

`docs/postgresql-compatibility.md` said locking reads are rejected with `0A000` while the parser
returned `42601`; nothing checks the SQLSTATEs that document names. Add a test that runs one
statement per row of the document that names a SQLSTATE and compares the server's answer, so the
document cannot drift from the engine (from the MS-0036 suggestion triage).

## Outcome

- Added `crates/rizzdb-server/tests/suite/sqlstate_doc_parity.rs` (`documented_postgresql_sqlstates_match_live_server`),
  which parses every backticked 5-character SQLSTATE code from both markdown table rows and prose in
  `docs/postgresql-compatibility.md` via `include_str!` and executes a live `pgwire` probe against
  `rizzdb-server` for every `(table row, SQLSTATE)` pair and every prose SQLSTATE:
  - `Async pub/sub` (`LISTEN`, `UNLISTEN`, `NOTIFY` -> `0A000`),
  - Core scalar types (`22003`, `22007`, `22008`, `22P02`),
  - `DECIMAL`/`NUMERIC` > 38 digits (`22003`),
  - Expressions/regex/math (`2201B`, `2201E`, `2201F`),
  - `ON CONFLICT DO UPDATE` affecting the same row twice (`21000`),
  - Transactional DDL FCW conflict (`40001`),
  - `SELECT ... FOR UPDATE` (`55P03` `NOWAIT`, `40001` SI conflict, `40P01` deadlock),
  - Section 6 prose codes (`23001` FK `RESTRICT`, `23503` FK `NO ACTION` & missing parent, `25P02`
    aborted transaction block).
- The test fails immediately if any existing or newly added row/prose entry in
  `docs/postgresql-compatibility.md` names a SQLSTATE without a live server assertion or returns a
  different SQLSTATE.
- Caught and fixed genuine doc drift in `docs/postgresql-compatibility.md`: `SELECT ... FOR UPDATE /
  FOR SHARE` was still listed as `Planned` / `42601` even though row locks (`ADR-0082`, `55P03`,
  `40P01`, `40001`) shipped in `MS-0039`; updated the matrix row to `Supported`.

