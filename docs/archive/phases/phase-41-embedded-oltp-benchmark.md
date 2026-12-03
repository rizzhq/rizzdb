# Phase 41 — Repeatable embedded OLTP benchmark (`rizzdb-experiment oltp-embedded`) and SQLite comparison runner

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `B1` ("Standing comparison table (PG, SQLite, DuckDB)")

## Goal

Promote the embedded OLTP benchmark (built as a scratch harness during Phases 36–40) into the
repository as a first-class, repeatable measurement command in `rizzdb-bench` and a companion
comparison script against native `libsqlite3`.

## Work items

1. **`rizzdb-bench::oltp_embedded` and `rizzdb-experiment oltp-embedded` (`crates/rizzdb-bench/src/oltp_embedded.rs`, `lib.rs`, `main.rs`):**
   - Plain measurement build (no `verify` / `testing` feature; prints `testing: off` as required by `scripts/check-bench-plain.py`).
   - Deterministic `ChaCha8Rng` driver over `accounts(id INT PRIMARY KEY, balance INT, payload TEXT)` measuring bulk load + disk size, warm point reads (Txn / projected / `PreparedSql`), 100-row PK range scans (RO API / `PreparedSql`), and mixed 50/40/10 OLTP (`Sync` and `Async`).
   - Supports `--dir`, `--rows`, `--reads`, `--scans`, `--sync-ops`, `--async-ops`, `--storage lsm|column|reference`, `--seed`, and `--json`.
   - Smoke-checked in `scripts/check-bench-plain.py` (12/12 commands, `testing: off`).
2. **SQLite comparison runner (`scripts/bench/oltp-compare-sqlite.py`):**
   - Compiles and runs an equivalent single-threaded C `libsqlite3` (`WAL`, `synchronous=FULL` / `NORMAL`, prepared statements) harness in a temporary directory alongside `rizzdb-experiment oltp-embedded --json` and prints a side-by-side Markdown comparison table.
   - Passes `ruff check` and `python3 -m py_compile`.

## Exit criteria

1. `rizzdb-experiment oltp-embedded` builds without `verify`, passes `scripts/check-bench-plain.py`, and has a unit test verifying deterministic output and JSON round-trip.
2. `scripts/bench/oltp-compare-sqlite.py` passes `ruff` and `py_compile` and produces a clean devbox release comparison table recorded in `## Outcome`.
3. Workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest -p rizzdb-bench`, and `scripts/check-bench-plain.py`).

## Outcome

Measured on the devbox via `./scripts/bench/oltp-compare-sqlite.py` (release measurement build, `testing: off`, 100,000 rows, 1 thread):

| Workload (100,000 rows, 1 thread) | RizzDB Row-LSM | RizzDB Column | SQLite 3.45.1 | Ratio (LSM/SQLite) |
| --- | ---: | ---: | ---: | ---: |
| Bulk load (1k/txn, Sync) | 93,655 rows/s (1068 ms) | 86,381 rows/s (1158 ms) | 135,319 rows/s (739 ms) | **0.69×** |
| On-disk size after load | 14.21 MiB | 11.04 MiB | 3.90 MiB | — |
| Point read (prepared SQL, 1 txn/op) | 346,361 ops/s (p50 2.0 µs) | 335,591 ops/s (p50 2.1 µs) | 253,474 ops/s (p50 3.6 µs) | **1.37×** |
| Point read (1 txn, projected / prep) | 560,747 ops/s (p50 1.0 µs) | 567,915 ops/s (p50 1.0 µs) | 1,196,971 ops/s (p50 0.8 µs) | **0.47×** |
| Range scan 100 rows (RO API) | 14,896 ops/s (p50 61.8 µs) | 14,571 ops/s (p50 63.2 µs) | 47,623 ops/s (p50 19.6 µs) | **0.31×** |
| Range scan 100 rows (prepared SQL) | 9,193 ops/s (p50 100.1 µs) | 8,656 ops/s (p50 106.3 µs) | 47,623 ops/s (p50 19.6 µs) | **0.19×** |
| Mixed OLTP 50/40/10 (Sync / FULL) | 844 ops/s (p50 1586.3 µs) | 869 ops/s (p50 1327.9 µs) | 842 ops/s (p50 53.5 µs) | **1.00×** |
| Mixed OLTP 50/40/10 (Async / NORMAL) | 97,424 ops/s (p50 11.8 µs) | 80,147 ops/s (p50 6.4 µs) | 41,042 ops/s (p50 7.6 µs) | **2.37×** |

**Verification (local checks only; shellcheck not run):**
- `ruff check scripts/bench/oltp-compare-sqlite.py scripts/check-bench-plain.py`
- `python3 -m py_compile scripts/bench/oltp-compare-sqlite.py scripts/check-bench-plain.py`
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo clippy --workspace --lib --bins -- -D warnings`
- `cargo xtask check-disallowed`
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`
- `cargo nextest run -p rizzdb-bench oltp_embedded`
- `scripts/check-bench-plain.py` (12 commands, `testing: off`)
- `./scripts/bench/oltp-compare-sqlite.py` (release build, 100k rows)

