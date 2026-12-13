---
id: ISS-j2c4
title: "Rewrite docs/testing.md as a complete system-first testing guide and deduplicate AGENTS.md / process docs"
status: done
priority: P1
milestone: MS-0030
depends: [ISS-5xaz, ISS-d78s]
created: 2026-12-13
closed: 2026-12-13
---

# ISS-j2c4 — Rewrite docs/testing.md as a complete system-first testing guide and deduplicate AGENTS.md / process docs

## Goal

`docs/testing.md` currently reads as a list of local budget rules and devbox workarounds without
explaining the whole testing system or *why* each verification layer exists. Major parts of the
actual system are undocumented or scattered across `AGENTS.md`, `docs/development-process.md`,
and workflow files (`tests/model`, `tests/seed`, `crates/rizzdb-query/tests/slt`,
`sql_oracle_harness`, custom-allocator memory-bound tests, `fuzz/` + `scripts/fuzz-smoke.py`,
`scripts/test-pg-drivers.py`, `scripts/verify-orm-compat.py`, `macos-smoke`, and `testing` /
`verify` feature isolation). Meanwhile, `AGENTS.md` duplicates long lists of test commands and
flags that drift whenever `check-closeout.py` or workflows change.

Make `docs/testing.md` the single, clear, system-first documentation of RizzDB's testing
architecture, and simplify `AGENTS.md` and `docs/development-process.md` to reference it without
duplication:

1. **Rewrite `docs/testing.md`** around the whole system and its rationale:
   - **Philosophy (why a database engine tests this way):** core DB failure modes (crash data loss,
     compaction corruption, MVCC/SSI isolation violations, row/column/index divergence, decoder
     panics/OOMs, real-client PG incompatibilities) and the 4 guiding principles (determinism via
     `SimVfs` + `RIZZDB_SEED=`, independent oracles, fast-vs-deep split, production feature
     isolation).
   - **Complete map of all testing layers** (what risk each layer covers, where it lives, how it
     works, when it runs):
     - Shared deterministic foundations (`SimVfs`, `tests/seed`, `tests/model`, `testing`/`verify`
       features and why production/measurement builds stay decoupled).
     - Fast tier (`unit`, grouped `tests/fast` / `tests/suite`, SQL Logic Tests under
       `crates/rizzdb-query/tests/slt/`, unified `dev`/`test` Cargo profile).
     - Oracles & differentials (`tests/diff`, `mod diff`, `sql_oracle_harness`, `release`
       `[profile.differentials]` vs. `release-checked`, `RIZZDB_STORAGE=column`,
       `RIZZDB_LSM_TINY=1`).
     - Concurrency, crash recovery & memory bounds (`loom` vs. `shuttle` — when to use each;
       standalone custom-allocator `#[global_allocator]` memory-bound binaries; `tests/slow` and
       `crash-campaign`).
     - Decoders & fuzzing (`fuzz/` 9 targets + corpus; clear statement that `fuzz-smoke.py` is
       corpus replay + brief mutation smoke, distinct from long coverage-guided `cargo-fuzz`).
     - External compatibility & cross-OS (`verify-pg-compat.py` live PG 19 / `pg_regress` /
       SQLancer / SQLsmith / Hermitage + Elle + `pg_isolation`, `test-pg-drivers.py`,
       `verify-orm-compat.py`, `macos-smoke` for Darwin/BSD socket & POSIX differences).
   - **CI workflows overview & everyday commands:** concise table of `.github/workflows/` plus the
     small set of commands after `ISS-5xaz` and `ISS-d78s` (local crate iteration, 1:1 pre-push
     gate, nightly deep verification).
   - **Reproduction & debugging:** `RIZZDB_SEED=`, `RIZZDB_STORAGE=`, `RIZZDB_LSM_TINY=`,
     `CARGO_PROFILE_DEV_DEBUG=line-tables-only`, and inspecting slow tests via `nextest`.
   - **Practical checklist for adding tests** at the end (removing devbox workarounds like
     `UV_CACHE_DIR`, 2-vCPU micro-budget tables, and suggestion-box process instructions that
     belong in `docs/development-process.md`).
2. **Simplify & synchronize `AGENTS.md` and `docs/development-process.md` (and `README.md` if
   needed):** remove duplicated command lists and deleted flags (`--changed`, `--nightly-smoke`,
   `--check-junit`, `--from`), keeping `AGENTS.md` short and pointing to `docs/testing.md` as the
   single source of truth.

## Outcome

Delivered as specified:

- Rewrote `docs/testing.md` as a complete, system-first testing architecture guide covering:
  1. Database testing philosophy and the 4 core principles (determinism, independent oracles,
     fast-vs-deep verification, strict `testing`/`verify` feature isolation);
  2. Shared foundations (`SimVfs` + `SimClock`, `tests/seed`, `tests/model`, `testing`/`verify`
     gates, unified `dev`/`test` Cargo profile);
  3. Complete 5-layer verification map (unit / `tests/fast` / `tests/suite` / `slt` / static
     lints; multi-storage & model differentials / `sql_oracle_harness` / `release` vs.
     `release-checked` / `lsm-tiny` / `storage-column`; `loom` vs. `shuttle` / standalone
     custom-allocator `#[global_allocator]` memory-bound binaries / `tests/slow` + `crash-campaign`;
     `fuzz/` 9 targets + corpus + `fuzz-smoke.py`; live PG 19 / SQLancer / Hermitage + Elle /
     `pg_isolation` / real PG drivers / ORM suites / `macos-smoke`);
  4. Full `.github/workflows/` table, `nightly.yml` `build-artifacts` sharing, everyday commands,
     reproduction/debugging guide, and a concise 8-point test-writing checklist at the end.
- Slimmed `AGENTS.md` (`132 -> 86` lines) and deduplicated `docs/development-process.md`, removing
  all duplicated command blocks and deleted flags (`--changed`, `--nightly-smoke`, `--check-junit`,
  `--from`, `--fast`) so `docs/testing.md` is the single source of truth.
- **Verification:** `rg` confirmed zero stale flags across `AGENTS.md`, `docs/testing.md`,
  `docs/development-process.md`, `README.md`, and `.claude/`; `scripts/records.py check` (`450 ok`)
  and `cargo xtask check-disallowed` (all rules + 908-file reference check) green.

