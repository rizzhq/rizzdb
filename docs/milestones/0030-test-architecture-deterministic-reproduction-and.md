---
id: MS-0030
title: "Test architecture, deterministic reproduction, and CI consolidation"
status: active
created: 2026-12-13
---

# MS-0030 — Test architecture, deterministic reproduction, and CI consolidation

## Goal

Simplify RizzDB's test and CI architecture by removing accumulated accidental complexity while
preserving full database verification signal ahead of `MS-0029`:

1. **Structural tier model & deduplicated CI (`ISS-fs8r`, done):** replace the hand-maintained
   `[profile.differentials]` regex in `.config/nextest.toml` with structural filters and remove
   duplicate workflow definitions (`pg-drivers.yml`).
2. **100% reliable `RIZZDB_SEED=` reproduction (`ISS-mag3`, done):** fix `async_crash_loops` and
   audit `seed::env_seed().is_none()` guards so every printed `RIZZDB_SEED=` command executes the
   failing branch deterministically.
3. **Scoped `nightly.yml` storage/LSM jobs (`ISS-3a3a`, done):** scope `storage-column` and
   `lsm-tiny` in `nightly.yml` to storage/LSM-dependent crates instead of re-running the entire
   workspace 3×.
4. **Fast push gate under budget (`ISS-kfde`, done):** trim or re-tier slow tests in
   `[profile.ci]` so the fast tier stays snappy with 0 tests `>= 1.0 s`.
5. **Radically simplify `check-closeout.py`, `ci.yml`, and fast-tier execution (`ISS-5xaz`):**
   strip accidental complexity out of `scripts/check-closeout.py` (~1,200 → ~200–300 lines: drop
   the custom parallel lane scheduler, JUnit XML/budget parser, cold-run heuristics, `--changed`
   graph solver, `--from` slicer, and `.config/nextest.toml` regex parser; rely on native
   `cargo-nextest` `slow-timeout` and keep a tiny 1:1 pre-push entrypoint matching `ci.yml`),
   remove `nightly-smoke` from push `ci.yml` (keep push CI fast and cheap in `dev`), stop
   compiling unexecuted `diff`/`slow`/`column_scan` binaries in `[profile.ci]` via simple
   explicit target selection, and clean stale docstrings in verification scripts.
6. **Shared compiled artifacts in `nightly.yml` (`ISS-d78s`):** eliminate 3× duplicate
   `release-checked` builds across `full`/`lsm-tiny`/`storage-column` via `cargo nextest archive`
   and 3× duplicate `rizzdb-server` builds across `pg-drivers`/`pg-compat`/`orm-compat` via a
   shared binary artifact, removing Rust toolchain setup and compilation from those 5 jobs.
7. **System-first testing documentation & aligned agent instructions (`ISS-j2c4`):** rewrite
   `docs/testing.md` so it documents the **entire** testing system and **why** each layer exists
   (philosophy, deterministic foundations, every test/oracle/fuzz/compatibility layer, CI map,
   reproduction, and a concise rules checklist at the end), and trim duplicate command lists and
   deleted flags out of `AGENTS.md` and `docs/development-process.md`.

## Exit criteria

1. **All 7 issues `done` (`ISS-fs8r`, `ISS-mag3`, `ISS-3a3a`, `ISS-kfde`, `ISS-5xaz`, `ISS-d78s`,
   `ISS-j2c4`)** with `scripts/check-scripts.py` green.
2. **Minimal, 1:1 test runner & push CI:** `scripts/check-closeout.py` is stripped to a thin,
   readable runner (`<= 350` lines) with zero custom JUnit/budget parsing, parallel lane
   scheduling, or `cargo metadata` target/graph solvers; push `ci.yml` runs a single fast `dev`
   Rust gate (no `nightly-smoke` `release-checked` build on push) and does not compile skipped
   `diff`/`slow`/`column_scan` test binaries while executing the exact same `[profile.ci]` test
   set.
3. **Zero duplicate builds in `nightly.yml`:** `full`, `lsm-tiny`, and `storage-column` share one
   compiled `release-checked` `cargo nextest archive`, and `pg-drivers`, `pg-compat`, and
   `orm-compat` share one compiled `rizzdb-server` binary artifact (zero Rust compilation in those
   downstream jobs).
4. **Deterministic seed reproduction & fast push gate:** `RIZZDB_SEED=` deterministically
   reproduces all audited branches, and `[profile.ci]` runs with 0 tests `>= 1.0 s` (guarded
   natively by `.config/nextest.toml` `slow-timeout`).
5. **Complete, system-first testing documentation:** `docs/testing.md` explains the entire
   testing architecture (including `SimVfs`, `tests/seed`, `tests/model`, `slt`, `sql_oracle_harness`,
   `loom`/`shuttle`, custom-allocator memory bounds, `fuzz/`, PG19/driver/ORM suites, `macos-smoke`,
   and `testing`/`verify` feature isolation) and *why* each layer exists; `AGENTS.md` and
   `docs/development-process.md` contain zero stale or duplicated test command lists.
6. **Green closeout & triage:** Push CI green on every commit, full `nightly.yml` green on the
   milestone-closing commit, and `docs/suggestions.md` audited and triaged before close.

## Protocol

- Verify script and workflow changes with `scripts/check-scripts.py` and the simplified
  `scripts/check-closeout.py --pre-push` gate (verifying identical `[profile.ci]` test count
  before and after `ISS-5xaz`).
- Verify `scripts/check-closeout.py` line count (`<= 350` lines) and confirm push `ci.yml` runs
  cleanly without `nightly-smoke` or skipped `diff`/`slow`/`column_scan` builds.
- Run a full `nightly.yml` matrix on the milestone-closing commit verifying artifact reuse across
  `full`/`lsm-tiny`/`storage-column` and `pg-drivers`/`pg-compat`/`orm-compat` before moving
  `MS-0030` to `in-review`.

## Scope

**In scope:** `.config/nextest.toml`, `.github/workflows/` (`ci.yml`, `nightly.yml`),
`scripts/check-closeout.py` and `scripts/tests/check_closeout_test.py`, stale docstrings in
verification scripts, `docs/testing.md`, `AGENTS.md`, `docs/development-process.md`, and
`docs/roadmap.md`.

**Out of scope:** Engine architecture refactors (`MS-0029`), new SQL features (`MS-0023`), GCP
deployment ops (`MS-0024`), adversarial test additions (`ISS-n7jd`, moved to backlog), and
analytical scaling (`MS-0010`).
