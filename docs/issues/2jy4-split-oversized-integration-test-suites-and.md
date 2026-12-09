---
id: ISS-2jy4
title: "Split oversized integration test suites and tighten fast-tier test timing budget"
status: done
priority: P2
milestone: MS-0018
depends: [ISS-tcst]
created: 2026-12-08
closed: 2026-12-09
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

## Outcome

Split the three largest test monoliths in the workspace into focused domain submodules without
adding any new top-level integration test binaries (keeping the consolidated 20-binary layout
from `ISS-t47s`), and eliminated every fast-tier (`--profile ci`) test exceeding the 5 s nextest
warning threshold on the 2-vCPU Linux VM:

### 1. Pure structural test monolith splits (`2f1413e`)
- **`crates/rizzdb-query/tests/fast/sql.rs` (8,684 LOC) → `sql/`** (same `rizzdb-query::fast`
  binary, all 57 tests preserved):
  - `mod.rs` (43 LOC; shared `query_rows` & `wait_ordered_indexes_ready` helpers)
  - `expressions_cte.rs` (1,555 LOC, 9 tests)
  - `json_facets.rs` (1,530 LOC, 8 tests)
  - `pk_pushdown.rs` (1,453 LOC, 10 tests)
  - `ordered_index.rs` (1,118 LOC, 6 tests)
  - `ddl_dml.rs` (1,114 LOC, 10 tests)
  - `aggregates.rs` (1,002 LOC, 8 tests)
  - `joins.rs` (930 LOC, 6 tests)
- **`crates/rizzdb-txn/src/index/tests.rs` (2,900 LOC) → `index/tests/`:** `mod.rs` (254),
  `prune.rs` (458), `banded_and_install.rs` (503), `faults_and_freshness.rs` (551),
  `histories.rs` (1,142).
- **`crates/rizzdb-lsm/src/encoding/tests.rs` (2,710 LOC) → `encoding/tests/`:** `mod.rs` (809),
  `fused_select.rs` (977), `codecs_and_json.rs` (929).
- **Tooling & filter sync:** Updated `.config/nextest.toml` for the moved `sql::aggregates::*`
  and `index::tests::*` paths (and removed the stale `columnar` branch from `[profile.differentials]`),
  registered the new `src/**/tests/*.rs` files in `tools/xtask/src/count.rs`, and taught
  `is_production_name` in `tools/xtask/src/lint.rs` to treat `src/**/tests/*.rs` as test files.
- Largest remaining test file across the entire workspace is now `colscan_tests.rs` (2,419 LOC;
  every test file is `< 2,500` LOC).

### 2. Fast-tier (`--profile ci`) timing budget cleanup
- **`crates/rizzdb-demo-shop/tests/suite/`:** Added an `open_in_memory()` helper in `main.rs`
  matching `open_or_create`'s `DatabaseConfig::embedded()` limits and switched `admin_lifecycle.rs`
  and `http_api.rs` (which exercise HTTP/admin/SQL/FTS/facet logic without inspecting on-disk
  files) off `StdVfs` `fdatasync` overhead while keeping `otel_monitoring.rs` and
  `seed::tests::seed_small_and_reopen_idempotent` on real `StdVfs` + `ReadAheadVfs`. Zero
  assertions weakened.
- **`.config/nextest.toml`:** Deferred `facets::filtered_counts_over_an_index_built_online::{lsm,column}`
  (real writer-thread contention spikes up to `7.83 s` under parallel load) from `[profile.ci]` to
  `default`/Nightly (matching the existing `filtered_counts_equal_a_scan_oracle::{lsm,column}`
  pattern while keeping `::reference` in `ci` and all three variants in `default`/Nightly).

### Before / after measurements (2-vCPU Linux VM)

| Metric | Before (`e58fd90`) | After (`ISS-2jy4`) | Delta |
| --- | ---: | ---: | ---: |
| Workspace total tests (`cargo nextest list --workspace`) | 1,750 | 1,750 | 0 |
| Fast-tier tests (`--exclude rizzdb-bench --profile ci`) | 1,515 | 1,513 | -2 (kept in `default`/Nightly) |
| Incremental `cargo test -p rizzdb-query --test fast --no-run` (touch SQL test) | 15.61 s | 6.80 s | **-56.4% (2.3× faster)** |
| `rizzdb-demo-shop::suite` (`--profile ci`, standalone) | 12.08 s (**3 slow > 5 s**: 6.03 s, 5.15 s, 5.02 s) | 7.89 s (**0 slow**: max 4.14 s) | **-34.7%** |
| Full `--profile ci` slow warnings (`> 5.0 s`) | 1–3 slow (up to 7.83 s) | **0 slow** (max 4.46 s) | **0 slow** |
| Local `scripts/check-closeout.py --pre-push` (2 vCPU) | 157.1 s (1 slow) | **131.1 s (0 slow)** | **-16.5%** |
| Standalone `memory_endpoint` / `missing_assets` tests | 1.35 s / 1.09 s | 0.21 s / 0.21 s | **5.2–6.4× faster** |

### Verification
- `scripts/check-closeout.py --pre-push` (`fmt`, `clippy --all-targets`, `xtask`, `records check`,
  1,513/1,513 `ci` tests with 0 slow warnings), `cargo clippy --workspace --lib --bins -- -D warnings`,
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo xtask count-lines`, and
  `cargo nextest run -p xtask` (17/17) all pass locally. Hosted `CI` + full `Nightly` dispatched
  on push.


