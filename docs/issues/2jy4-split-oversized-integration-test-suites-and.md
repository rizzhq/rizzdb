---
id: ISS-2jy4
title: "Split oversized integration test suites and tighten fast-tier test timing budget"
status: in-progress
priority: P2
milestone: MS-0018
depends: [ISS-tcst]
created: 2026-12-08
---

# ISS-2jy4 — Split oversized integration test suites and tighten fast-tier test timing budget

## Goal

Integration and unit test files have grown into large monoliths that slow down incremental test
compilation and linking, and several fast-tier (`--profile ci`) tests have crept toward the 15 s
CI timeout guardrail:
- `crates/rizzdb-query/tests/sql.rs` (**8,684 LOC** in a single integration test file)
- `crates/rizzdb-txn/src/index/tests.rs` (2,900 LOC)
- `crates/rizzdb-lsm/src/encoding/tests.rs` (2,708 LOC)
- `crates/rizzdb-txn/src/lsm/colscan_tests.rs` (2,419 LOC)
- `crates/rizzdb-txn/tests/recovery_v2.rs` (2,327 LOC), `crates/rizzdb-log/tests/recovery_v2.rs`
  (2,103 LOC), `crates/rizzdb/tests/facade_and_server.rs` (1,939 LOC)

When this issue closes:
- `crates/rizzdb-query/tests/sql.rs` (and any other top-offender test monoliths) is organized into
  focused submodules by domain (preserving shared helpers without multiplying link-heavy standalone
  integration binaries unnecessarily, and keeping full test coverage intact).
- The top slowest tests in `cargo nextest run --workspace --profile ci` (from `junit.xml`) are
  audited so no test hovers near the 15 s CI timeout (target: every `ci`-profile test comfortably
  under 5 s on standard runners).
- Exact before/after test counts, incremental test compile times, and slowest `ci` test timings are
  recorded in `## Outcome`.

