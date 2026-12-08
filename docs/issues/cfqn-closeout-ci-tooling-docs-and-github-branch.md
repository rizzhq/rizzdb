---
id: ISS-cfqn
title: "Closeout, CI, tooling, docs, and GitHub branch hygiene"
status: done
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-cfqn — Closeout, CI, tooling, docs, and GitHub branch hygiene

## Goal

Process, CI, script, and repository hygiene drifted during the demo sprint:

1. **Slow closeout release differentials:**
   `cargo nextest run --workspace --release --profile differentials` in `scripts/check-closeout.py`,
   `.github/workflows/nightly.yml`, and `AGENTS.md` compiles every workspace crate's test binaries in
   release mode even though `.config/nextest.toml`'s `[profile.differentials]` selects tests from
   only 4 crates (`rizzdb-txn`, `rizzdb-query`, `rizzdb-lsm`, `rizzdb-bench`), costing ~7–10 min of
   wasted rustc time per closeout on 2-vCPU VMs.
2. **CI workflows, scripts, nextest filters, and misc repo files:** Audit `.github/workflows/*`,
   `scripts/*` (including `scripts/check-scripts.py`), `.config/nextest.toml` (prune obsolete
   test filter names that no longer match any test), `tools/standing-driver`, `Dockerfile`s, and
   `docs/` for stale references, dead scripts, unused files, or friction.
   *(Note: the 7 obsolete remote GitHub branches, `MS-0014`/`MS-0017` closure, and the 5-entry
   `docs/suggestions.md` triage were completed when activating `MS-0018`.)*

When this issue closes:
- Closeout and Nightly `differentials` scope compilation strictly to the crates containing
  differential tests (verified to run the exact same test count before/after) with measured compile
  time savings recorded in `## Outcome`.
- Obsolete `.config/nextest.toml` filters, stale workflow comments/steps, and dead scripts or repo
  files are pruned.
- `scripts/check-scripts.py`, `scripts/records.py check`, and `cargo xtask check-disallowed` pass
  cleanly.

## Outcome

### Changes landed

1. **Exact-target release differentials (`scripts/check-closeout.py`, `.github/workflows/nightly.yml`,
   `AGENTS.md`, `.config/nextest.toml`):**
   - Added `differentials_targets()`, `differentials_cmd()`, and `--differentials` mode to
     `scripts/check-closeout.py`, dynamically parsing `[profile.differentials]` from
     `.config/nextest.toml` into a single unified `cargo nextest run` invocation targeting only
     the 4 crates (`rizzdb-bench`, `rizzdb-lsm`, `rizzdb-query`, `rizzdb-txn`), `--lib`, and
     the 22 unique `--test` target names (27 test binaries total vs ~110 binaries under
     `--workspace`).
   - Updated `.github/workflows/nightly.yml` (`differentials` job), `AGENTS.md`, and
     `.config/nextest.toml` to invoke `scripts/check-closeout.py --differentials`, keeping
     `.config/nextest.toml` as the single source of truth.
   - Added unit tests in `scripts/tests/check_closeout_test.py` asserting exact target parsing
     and verifying `nightly.yml` invokes `scripts/check-closeout.py --differentials` so the
     script and workflow cannot drift.
   - Verified `cargo nextest list` parity: `--workspace --profile differentials` and the scoped
     command select the **exact same 135 tests** (`133` executed in release, `equal=True`).
   - **Measured compile-time savings (clean `CARGO_TARGET_DIR`, 2-vCPU Linux VM, release `--no-run`):**
     - Unscoped `--workspace` (~110 binaries, incl. `rustls`/`ring`/`ureq`/`rizzdb-demo-shop`/`rizzdb-otel`/`xtask`): **>600 s** (timed out at 10 min cap).
     - Crate-only `-p` (4 crates, `--lib --tests`, 61 binaries): **>600 s** (still compiled all 35 `rizzdb-txn` + 6 `rizzdb-bench` + 8 `rizzdb-lsm` + 8 `rizzdb-query` test binaries).
     - Exact-target `scripts/check-closeout.py --differentials` (27 binaries, 0 TLS/HTTP/app crates): **463.4 s** (`7m 42s`, `target/release` = **526.4 MiB**).
2. **No-TLS build guard (`ADR-0050`):**
   - Added `cargo check -p rizzdb --no-default-features --all-targets` to `scripts/check-closeout.py`,
     `.github/workflows/nightly.yml`, and `AGENTS.md`.
3. **Eliminated `background_errors` CI timeout / hang flake:**
   - Diagnosed a live CI failure on `ec6f914` (`rizzdb-txn::background_errors::a_failing_flush_is_recorded_returned_as_the_stall_cause_and_cleared` timing out at 15 s): `admit_storage` (`crates/rizzdb-txn/src/storage.rs`) incremented `counters.stalls` before reading `started = clock.now()`, so `stalled_commit` (`crates/rizzdb-txn/tests/background_errors.rs`) could advance `SimClock` once before `started` was captured, leaving the committer parked forever.
   - Moved `started = clock.now()` before `counters.stalls.fetch_add(1, Release)` in `storage.rs` and made `stalled_commit` advance `SimClock` in a loop until `!committer.is_finished()`. Verified **20/20** stress iterations pass in 1.59 s.
4. **Workflow, nextest, script, and Docker hygiene:**
   - Audited every `binary_id(...)` and `test(=...)` entry in `.config/nextest.toml` against all 1,759 live workspace tests: **0 obsolete filters** (every entry matches live tests; `::slow::` retained as the documented convention).
   - Audited all 22 scripts under `scripts/` and `scripts/bench/`: every script is actively referenced by workflows, docs, or benchmarks; zero dead scripts.
   - Removed the stale Dec 1 schedule troubleshooting comment from `.github/workflows/nightly.yml` (verified scheduled runs fire normally).
   - Trimmed Docker build context in `.dockerignore` by excluding `docs/`, `scripts/`, and `tests/fixtures/` (~40 MiB of 53 MiB, keeping `tests/model` and `tests/seed` workspace members), removed unused `pkg-config` from `crates/rizzdb-demo-shop/Dockerfile`, and combined its two release `cargo build` commands into one unified invocation.

### Verification

- `cargo fmt --all --check`: pass
- `cargo clippy --workspace --all-targets -- -D warnings`: pass
- `cargo clippy --workspace --lib --bins -- -D warnings`: pass
- `cargo xtask check-disallowed`: pass
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`: pass
- `scripts/records.py check`: pass (0 open suggestions)
- `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py`: pass (42 Python files, all 16 unit test suites including updated `check_closeout_test.py`, `check-move.py`, `check_mir.py`; shellcheck not run locally — covered by `scripts.yml` in CI)
- `cargo nextest run -p rizzdb-txn --test background_errors --stress-count 20`: 20/20 passed (1.59 s)
- `cargo nextest run --workspace --profile ci`: 1540/1540 passed
- `scripts/check-closeout.py --differentials`: 133/133 passed (185.1 s)


