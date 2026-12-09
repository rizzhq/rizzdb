---
id: ISS-qxqz
title: "DX and tooling: fast --changed without recompiles, unified workspace features, parallel check-scripts, and full xtask DAG/lock lints"
status: planned
priority: P1
milestone: MS-0019
depends: []
created: 2026-12-09
---

# ISS-qxqz — DX and tooling: fast --changed without recompiles, unified workspace features, parallel check-scripts, and full xtask DAG/lock lints

## Goal

Eliminate recurring developer-loop build/script slowdowns surfaced in `docs/suggestions.md` and
strengthen static architectural lints in `tools/xtask` before executing the `MS-0019` hardening
issues:

1. **Fast `--changed` without upstream recompiles (`ISS-n6tr` suggestion):** Running
   `scripts/check-closeout.py --changed` (`-p <subset>`) right after `--workspace` (`--pre-push` /
   `--fast`) currently recompiles upstream workspace crates (~45 s + 22 s clippy) because Cargo
   unifies different optional/dev features under `--workspace` vs `-p <subset>`. Identify the
   diverging features and make alternating between `--changed` and `--pre-push`/`--fast` reuse
   compiled artifacts without rebuilding untouched upstream crates.
2. **Unified `rustix`/`rustls` workspace features (`ISS-xre9` suggestion):** Building
   `-p rizzdb --release` followed by `-p rizzdb-demo-shop --release` currently recompiles `rustix`,
   `rustls`, and the full `rizzdb-*` chain twice (~3m26s extra on 2 vCPU) because `ureq` activates
   additional features on shared workspace dependencies. Unify or align the minimal feature set so
   sequential single-package release builds reuse the shared dependency graph (without expanding
   `rizzdb --no-default-features` beyond `ADR-0050`).
3. **Parallel `scripts/check-scripts.py` (`ISS-gq5e` suggestion):** `scripts/check-scripts.py` runs
   16 Python test modules sequentially (~35–45 s). Run script test modules concurrently (and
   tighten unnecessary wait/subprocess overhead) so full `scripts/check-scripts.py` completes in
   under 10 s.
4. **Full workspace crate DAG enforcement in `tools/xtask` (`ADR-0041`):** Extend `foundation()`
   in `tools/xtask/src/lint.rs` so it enforces the complete allowed workspace dependency DAG across
   all crates (preventing inverted or layer-skipping imports), with fixture proof and unit tests.
5. **Unranked lock lint in `tools/xtask` (`ADR-0017` / Fable A4):** Add a token-level rule (with
   fixture proof) banning raw `std::sync::{Mutex, RwLock}` in engine crates outside explicitly
   documented/allow-listed low-level seams (such as `rizzdb-base`, `WalShared::sync_lock`,
   `RunFiles`, `Executor` pool), so new concurrency gates like `bulk_gate` cannot silently bypass
   lock ranking and `loom`.

When this closes: alternating `--pre-push` and `--changed` triggers zero upstream crate
recompilations; `-p rizzdb --release` + `-p rizzdb-demo-shop --release` does not double-compile
the shared dependency chain; `scripts/check-scripts.py` runs in under 10 s; and `cargo xtask
check-disallowed` proves and enforces both the full workspace DAG and the unranked-lock rule.
