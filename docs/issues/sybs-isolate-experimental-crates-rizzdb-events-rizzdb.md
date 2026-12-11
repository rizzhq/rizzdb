---
id: ISS-sybs
title: "Isolate experimental crates (rizzdb-events, rizzdb-otel, rizzdb-http) outside production builds and workspace gates"
status: done
priority: P1
depends: []
created: 2026-12-11
adrs: [ADR-0041, ADR-0050]
closed: 2026-12-11
---

# ISS-sybs — Isolate experimental crates (rizzdb-events, rizzdb-otel, rizzdb-http) outside production builds and workspace gates

## Goal

Three exploratory, use-case-specific crates (`rizzdb-events` bitmapist analytics, `rizzdb-otel`
observability backend, and `rizzdb-http` custom HTTP/1.1 server) lived inside `crates/` and the
root Cargo workspace, and `rizzdb`'s default `events` feature caused the production `rizzdb-server`
binary to compile and link `rizzdb-events` and `rizzdb-http` even though the server does not use
them.

Move `rizzdb-events`, `rizzdb-otel`, and `rizzdb-http` into a standalone `experimental/` workspace
excluded from root `Cargo.toml` members, remove `rizzdb-events` completely from `crates/rizzdb`,
enforce via `cargo xtask check-disallowed` that `rizzdb` and `rizzdb-server` never depend on
`experimental/` crates, and gate CI `fast` on `cargo check --manifest-path experimental/Cargo.toml
--all-targets` so experimental code stays buildable without dragging core test matrices or entering
production builds.

## Outcome

Delivered as specified:

- Moved `crates/rizzdb-events`, `crates/rizzdb-otel`, and `crates/rizzdb-http` into standalone
  workspace `experimental/` (`experimental/Cargo.toml`, `experimental/README.md`, excluded from
  root `Cargo.toml` members; `experimental/Cargo.lock` gitignored alongside `fuzz/Cargo.lock`).
- Removed `rizzdb-events`, `rizzdb::events`, `Database::events`, `Database::events_lazy`, and the
  `events` feature completely from `crates/rizzdb` (retaining core `DataType::Bytes` round-trip
  test in `crates/rizzdb/tests/suite/facade_and_server.rs`). Verified via `cargo tree` that both
  `rizzdb` and `rizzdb-server` have zero experimental or HTTP dependencies.
- Updated `crates/rizzdb-demo-shop` to depend directly on `rizzdb-events` via `db.engine_arc()`
  until `MS-0022` decouples the demo onto `pgwire`.
- Updated `WORKSPACE_DAG` (15 root workspace crates) and `edge_violates` (`EXPERIMENTAL_CRATES`)
  in `tools/xtask/src/lint.rs` and `tests/fixtures/deps/edges.txt` to statically forbid
  experimental dependencies in `rizzdb`, `rizzdb-server`, and core engine layers; amended
  `ADR-0041` and `ADR-0050`.
- Updated `.github/workflows/ci.yml`, `.github/workflows/nightly.yml`,
  `.github/workflows/eshop-crossdb.yml`, `scripts/check-closeout.py`, `scripts/fuzz-smoke.py`,
  `scripts/tests/check_closeout_test.py`, `fuzz/Cargo.toml`, and `README.md`.
- **Verification gate (local):** `scripts/check-closeout.py --fast` passed all 10 steps (`fmt`,
  `records check`, `xtask check-disallowed` uncached, `clippy --all-targets`, `clippy --lib --bins`,
  `rustdoc`, `cargo check -p rizzdb --no-default-features`, `cargo check (experimental)`,
  `doctests`, and `nextest (ci)` 1,368/1,368 passed), `scripts/check-scripts.py` passed (including
  `ruff`, `py_compile`, `shellcheck`, and 18/18 script tests), and `cargo metadata --locked`
  confirmed lockfile consistency.
