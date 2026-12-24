# Contributing to RizzDB

## How RizzDB Is Developed

RizzDB's day-to-day implementation is **AI-driven under human architectural direction**, guided by
strict engineering invariants, deterministic simulation, and automated oracles (see
[`AGENTS.md`](../../AGENTS.md) and the [Development Process](../project/development-process.md)).

Human database engineers, users, and reviewers are very welcome to contribute — especially where
human judgment and real-world experience add the highest leverage:

- **Architectural & design feedback:** critiques of our MVCC, LSM, index, query-engine, or wire
  design (see [Architecture](architecture.md) and [ADRs](../records/adr/README.md)).
- **Bug reports & minimal reproducers:** SQL edge cases, PostgreSQL driver/ORM incompatibilities,
  performance surprises, or crash/corruption reports.
- **Workloads & benchmarks:** real-world schemas, query mixes, and head-to-head comparisons.
- **Code & doc pull requests:** targeted fixes, new test/oracle cases, or improvements.

## Local Build & Test Setup

Requirements: Rust toolchain (auto-selected by `rust-toolchain.toml`), Python 3.12+, and
`cargo-nextest` (`cargo install cargo-nextest --locked`). Optional fast linker (`mold` or `lld`)
is auto-detected by `scripts/check-closeout.py`.

```bash
# Build and run the server
cargo run --release --bin rizzdb-server

# Fast iteration on a single crate
cargo nextest run -p rizzdb-txn --profile ci

# Pre-push verification gate (fmt, clippy, xtask lints, records, fast nextest, compat smoke)
scripts/check-closeout.py --pre-push
```

For deeper test tiers (`--pre-nightly`, `--differentials`, `loom`, `shuttle`, live PostgreSQL 19
and ORM suites), see [Testing & Verification](testing.md).

## Reference-First Design

Before designing a non-trivial engine change, study proven reference databases in `refs/` (populated
via `./scripts/fetch-refs.py`; topic index in [Reference Databases](../project/references.md)) —
compare 2–3 engines for invariants, edge cases, and failure modes rather than inventing from
scratch.

## Where Project Records & Process Live

- **Direction & readiness:** [Roadmap](../project/roadmap.md) and
  [Production Readiness Rubric](../project/readiness-rubric.md) (`cargo xtask health`)
- **Process & agent guide:** [Development Process](../project/development-process.md) and
  [`AGENTS.md`](../../AGENTS.md)
- **Records:** [ADRs](../records/adr/README.md), [Issues](../records/issues/README.md),
  [Milestones](../records/milestones/README.md), [Reviews](../records/reviews/README.md), and
  [Benchmarks](../records/experiments/README.md)
- **Dedicated benchmark host:** [Measurement Host on Google Cloud](../project/bench-gcp.md)
