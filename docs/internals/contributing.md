# Contributing to RizzDB

## Contribution Policy

RizzDB is dual-licensed under Apache-2.0 / MIT. We welcome contributions in the form of bug reports,
minimal reproducers, compatibility reports, and architectural feedback via
[GitHub Issues](https://github.com/rizzhq/rizzdb/issues). However, **we do not currently accept code
contributions (pull requests)**.

RizzDB's day-to-day implementation is AI-driven under tight human architectural direction, backed by
deterministic simulation and automated oracles. Keeping code changes internal lets us move quickly
while preserving strict architectural coherence; unsolicited PRs will be closed without merge.

## Where Community Feedback Adds the Most Value

- **Bug reports & minimal reproducers:** SQL edge cases, PostgreSQL driver/ORM incompatibilities,
  unexpected query plans, performance surprises, or crash/corruption reports.
- **Architectural & design feedback:** critiques of our MVCC, LSM, index, query-engine, or wire
  design (see [Architecture](architecture.md) and [ADRs](../adr/README.md)).
- **Real-world workloads & schemas:** mixed OLTP + search + analytics schemas and query mixes that
  stress realistic application patterns.
- **Security vulnerabilities:** report privately through GitHub Private Vulnerability Reporting —
  see [`SECURITY.md`](../../SECURITY.md).

## Local Build & Verification Setup

Requirements: Rust toolchain (auto-selected by `rust-toolchain.toml`), Python 3.12+, and
`cargo-nextest` (`cargo install cargo-nextest --locked`). Optional fast linkers (`mold` or `lld`)
are auto-detected by `scripts/check-closeout.py`.

```bash
# Build and run the server
cargo run --release --bin rizzdb-server -- --data ./data --listen 127.0.0.1:5432

# Fast iteration on a single crate
cargo nextest run -p rizzdb-txn --profile ci

# Local verification suite (fmt, clippy, xtask lints, fast nextest, compat smoke)
scripts/check-closeout.py --pre-push
```

For deeper verification tiers (`--pre-nightly`, `--differentials`, `loom`, `shuttle`, `cargo-kani`,
live PostgreSQL 19 and ORM suites), see [Testing & Verification](testing.md).
