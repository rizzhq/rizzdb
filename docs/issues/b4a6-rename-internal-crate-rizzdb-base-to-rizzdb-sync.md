---
id: ISS-b4a6
title: "Rename internal crate rizzdb-base to rizzdb-sync"
status: planned
priority: P2
milestone: MS-0029
depends: []
created: 2026-12-13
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
