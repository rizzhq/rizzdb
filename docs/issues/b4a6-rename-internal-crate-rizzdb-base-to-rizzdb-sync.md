---
id: ISS-b4a6
title: "Rename internal crate rizzdb-base to rizzdb-sync"
status: done
priority: P2
milestone: MS-0029
depends: []
created: 2026-12-13
adrs: [ADR-0041]
closed: 2026-12-14
---

# ISS-b4a6 — Rename internal crate rizzdb-base to rizzdb-sync

## Goal

`crates/rizzdb-base` is misleadingly named: "base" implies the lowest layer of the workspace,
whereas it actually sits *above* both `rizzdb-core` and `rizzdb-log` (its commit `stream` carries
`rizzdb_log::Record`) and is depended on only by `rizzdb-index` and `rizzdb-txn`. Its five modules
(~1.6k LOC: `sync`, `locks`, `cell`, `stream`, `clock`) are the concurrency and publication
primitives shared between the transactional engine and secondary indexes (`ADR-0041`).

When this issue closes:
1. Rename `crates/rizzdb-base` to `crates/rizzdb-sync` (or `crates/rizzdb-runtime` if `Executor` is
   also extracted alongside `clock` during `MS-0029`) across `Cargo.toml`, `crates/`, `tests/`, and
   `tools/xtask` dependency-direction and hidden-call lints.
2. Update living docs (`README.md`, `docs/architecture.md`) to match the new crate name.
3. Amend `ADR-0041` (`scripts/records.py adr amend ADR-0041 --issue ISS-b4a6`) recording the rename
   (leaving accepted ADR bodies and closed historical records untouched).
4. `scripts/check-closeout.py --pre-push` (including `cargo xtask check-disallowed` and
   `scripts/records.py check`) passes cleanly.

## Behavior

1. **Crate rename (`crates/rizzdb-base` → `crates/rizzdb-sync`):**
   - Move `crates/rizzdb-base` to `crates/rizzdb-sync` via `git mv`, update package name to
     `rizzdb-sync`, update workspace `Cargo.toml` / `Cargo.lock`, and update all imports and
     manifest references across `crates/rizzdb-index`, `crates/rizzdb-txn`, and `crates/rizzdb`.
2. **Tooling, CI, and lints:**
   - Update `tools/xtask/src/lint.rs` (dependency-direction allow-list, lock re-export allow-list,
     non-workspace manifest check, and unit tests), `tests/fixtures/deps/edges.txt`,
     `tests/fixtures/locks/std_locks.rs`, `scripts/check-closeout.py`, and
     `.github/workflows/nightly.yml`.
3. **Living docs & ADR amendment:**
   - Update `README.md`, `docs/architecture.md`, and `docs/testing.md` to reference `rizzdb-sync`
     (`crates/rizzdb-sync`, `rizzdb_sync::locks::rank`).
   - Amend `ADR-0041` via `scripts/records.py adr amend ADR-0041 --issue ISS-b4a6` recording the
     rename without modifying accepted ADR bodies or historical records.

## Tests

- `scripts/check-scripts.py` (since `scripts/check-closeout.py` is updated).
- `scripts/check-closeout.py --pre-push` (including `cargo xtask check-disallowed` dependency
  direction, lock re-export, and fixture checks, plus `records.py check`, `clippy`, `rustdoc`,
  and full `ci` nextest).

## Outcome

- Renamed `crates/rizzdb-base` to `crates/rizzdb-sync` (package `rizzdb-sync`) across workspace
  `Cargo.toml` / `Cargo.lock`, `crates/rizzdb-index`, `crates/rizzdb-txn`, and `crates/rizzdb`.
- Updated workspace lints and fixtures (`tools/xtask/src/lint.rs`, `tests/fixtures/deps/edges.txt`,
  `tests/fixtures/locks/std_locks.rs`), `scripts/check-closeout.py`, and
  `.github/workflows/nightly.yml`.
- Updated living docs (`README.md`, `docs/architecture.md`, `docs/testing.md`) and amended
  `ADR-0041` (`docs/adr/0041-foundation-crate-and-index-crate.md`) recording the rename while
  leaving accepted ADR bodies and historical records untouched.
- Verified via `scripts/check-scripts.py` (all checks passed, including `shellcheck`) and
  `scripts/check-closeout.py --pre-push` (8/8 steps passed, 1561/1561 tests).


