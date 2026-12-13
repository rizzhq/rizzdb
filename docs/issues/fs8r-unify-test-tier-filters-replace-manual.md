---
id: ISS-fs8r
title: "Unify test tier filters, replace manual differentials regex, and deduplicate CI workflows"
status: done
priority: P1
milestone: MS-0030
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-fs8r — Unify test tier filters, replace manual differentials regex, and deduplicate CI workflows

## Goal

Test tiers and CI workflows have accumulated evolutionary sprawl:

- `.config/nextest.toml` maintains a 25-line hand-written regex list of specific test names in
  `[profile.differentials]` (with legacy phase/batch comments) that silently drifts whenever new
  differential tests are added.
- `.github/workflows/` duplicates work across 9 workflows (e.g., `pg-drivers.yml` runs on push and
  is duplicated inside `nightly.yml`), and legacy comments referencing old decision-log rows remain
  in `ci.yml` and `.config/nextest.toml`.
- Several standalone top-level integration binaries and mixed-tier modules blur the boundary
  between `fast`, `suite`, `diff`, and `slow`.

Replace `[profile.differentials]` with a clean structural filter over `tests/diff/` (re-homing any
misplaced differential tests), deduplicate overlapping CI workflows, remove stale historical
comments from active workflow/config files, and document the clean tier boundaries in
`docs/testing.md`.

## Behavior

1. **Structural `[profile.differentials]` (`.config/nextest.toml`):**
   - Replace the 25-line hand-written test-name regex list with a structural filter:
     `binary_id(/::diff$/) | binary_id(rizzdb-txn::column_scan) | (binary_id(rizzdb-txn) & test(/::diff::/))`.
   - Move `crates/rizzdb-bench/tests/correctness.rs` into the grouped binary
     `crates/rizzdb-bench/tests/diff/` so every non-custom-allocator integration binary uses the
     standard `fast`/`suite`/`diff`/`slow` layout.
   - Wrap the three authority-equivalence unit differentials and `colscan_tests` in
     `crates/rizzdb-txn/src/lsm/tests.rs` inside `mod diff` so `test(/::diff::/)` selects them
     structurally while `[profile.ci]` continues to skip the `slow_*` authority tests.
   - Teach `scripts/check-closeout.py` (`differentials_targets`) to resolve `binary_id(/.../)`
     regexes dynamically via `cargo metadata` so `--differentials` stays scoped to the exact
     packages and test targets without a hardcoded list.
2. **Workflow deduplication & clean living comments (`.github/workflows/`):**
   - Remove `.github/workflows/pg-drivers.yml` because `nightly.yml` already runs the identical
     `pg-drivers` job with `mold` while `ci.yml` covers `rizzdb-server::suite` on every push.
   - Remove legacy `Phase N`, `P2 decision log`, and `Batch D` comments from `.config/nextest.toml`
     and `.github/workflows/{ci,nightly,scripts,deploy-demo}.yml`.
3. **Documentation:** update `docs/testing.md` with the structural `tests/diff/` + `mod diff`
   placement rule.

## Tests

- `scripts/check-scripts.py` (including updated unit tests in `scripts/tests/check_closeout_test.py`
  asserting structural `[profile.differentials]`, dynamic target resolution, absence of
  `pg-drivers.yml`, and zero legacy phase/decision-log comments in workflows/nextest).
- `scripts/check-closeout.py --differentials` (release-mode execution of the full structural
  differentials profile).
- `scripts/check-closeout.py --pre-push` (warm baseline + verifying `[profile.ci]` still passes
  and skips `tests/diff/` and `slow_*`).

## Outcome

Delivered as specified:

- Replaced the 25-line hand-maintained regex list in `.config/nextest.toml` `[profile.differentials]`
  with the 3-line structural filter `binary_id(/::diff$/) | binary_id(rizzdb-txn::column_scan) | (binary_id(rizzdb-txn) & test(/::diff::/))`.
- Re-homed `crates/rizzdb-bench/tests/correctness.rs` into the grouped `crates/rizzdb-bench/tests/diff/`
  binary (so only custom-`#[global_allocator]` tests remain top-level binaries) and wrapped
  `rizzdb-txn`'s unit authority-equivalence + `colscan_tests` differentials in `mod diff`.
- Updated `scripts/check-closeout.py` (`differentials_targets`) to resolve regex `binary_id(/.../)`
  patterns dynamically via `cargo metadata`, keeping `--differentials` compilation scoped to the
  exact packages and targets (`rizzdb-bench`, `rizzdb-lsm`, `rizzdb-query`, `rizzdb-txn`; `--lib`,
  `--test column_scan`, `--test diff`).
- Removed duplicate `.github/workflows/pg-drivers.yml` (keeping `pg-drivers` in `nightly.yml` with
  `mold`, while `ci.yml` covers `rizzdb-server::suite` on every push), cleaned legacy phase/decision-log
  comments across `.config/nextest.toml` and `.github/workflows/`, and updated `docs/testing.md`.
- **Verification (local checks):** `scripts/check-scripts.py` green (21/21 modules);
  `scripts/check-closeout.py --pre-push` green (`1583/1583` passed; baseline: `14` tests `>= 1.0 s`,
  `126.4 s` CPU-slot); `scripts/check-closeout.py --differentials` green (`356/356` passed in `154.8 s`
  under `--release`). Hosted push CI pending via `watch-ci.py`.
