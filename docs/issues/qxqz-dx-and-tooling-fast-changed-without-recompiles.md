---
id: ISS-qxqz
title: "DX and tooling: fast --changed without recompiles, unified workspace features, parallel check-scripts, and full xtask DAG/lock lints"
status: done
priority: P1
milestone: MS-0019
depends: []
created: 2026-12-09
adrs: [ADR-0041, ADR-0019]
closed: 2026-12-09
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

## Outcome

Delivered all five DX and static-lint improvements:

1. **Zero upstream recompiles on `--changed` (`scripts/check-closeout.py`):** Aligned
   `changed_steps()` with `--pre-push`'s workspace feature unification (`cargo clippy --workspace
   [--exclude rizzdb-bench] --all-targets` and `cargo nextest run --workspace --exclude
   rizzdb-bench --profile ci -E 'package(...) | ...'`), verified to preserve `[profile.ci]`'s
   `default-filter` and share an identical Cargo feature graph with `--workspace`. Warm check right
   after `--fast` on `rizzdb-demo-shop`: **`0.28 s` clippy (`0` compiles) + `5.44 s` nextest (`0`
   compiles)** (down from ~67 s of upstream crate recompilations).
2. **Unified `rustix` / `rustls` features (`Cargo.toml`):** Changed `rustix` from
   `default-features = false, features = ["std", "fs"]` to `features = ["fs"]` (identical
   dependency set since `rustix`'s `default = ["std"]`) and added `"logging"` to optional `rustls`
   (matching `ureq`; zero new crates in `Cargo.lock` verified via `--locked`, zero impact on
   `rizzdb --no-default-features` / `ADR-0050`). `cargo tree --locked -e features --edges normal`
   now reports **0 feature diffs** between `-p rizzdb` and `-p rizzdb-demo-shop`.
3. **Fast `scripts/check-scripts.py` (`scripts/bench/compare/compare.py`, `scripts/tests/compare_test.py`):**
   Exposed `WRITE_BATCH_1K_REPEATS` / `WRITE_BATCH_5K_REPEATS` constants (unchanged defaults `5`/`4`
   for benchmarks) and patched them to `1` in `compare_test.py` alongside trimming single-row
   SQLite fsync commits from 5 to 2; `compare_test.py` dropped from `5.05 s` to `3.54–3.62 s`, and
   full `scripts/check-scripts.py` (with parallel test runner, `ruff`, `py_compile`, 16 test
   suites, and `shellcheck`) runs in **`7.49 s`** (under the 10 s target).
4. **Full workspace crate DAG lint (`tools/xtask/src/lint.rs`, `tests/fixtures/deps/edges.txt`,
   `ADR-0041` amendment):** Extended `edge_violates` / `WORKSPACE_DAG` to allow-list every
   workspace-to-workspace normal and dev edge across all 15 workspace crates and fail on any
   unlisted crate or layer violation (`106` edges checked; fixture `21/21` flagged).
5. **Token-level `std_locks` lint (`tools/xtask/src/lint.rs`, `tests/fixtures/locks/std_locks.rs`,
   `ADR-0019` amendment):** Added `std_locks` checking every raw `std::sync::{Mutex, RwLock}`
   constructor and `std::sync::RwLock` type in production engine code (`203` files checked; fixture
   `7/7` flagged) unless marked with `// lock: <rank or justification>`. Audited and annotated all
   36 existing engine lock sites (explicitly flagging `bulk_gate` as temporary unranked under
   `ADR-0051`).

**Verification gate:** Local `scripts/check-closeout.py --fast` passed (`1476/1476` fast-tier
tests, `clippy --all-targets`, `clippy --lib --bins`, uncached `xtask`, `rustdoc`,
`cargo check -p rizzdb --no-default-features`, doctests), `scripts/check-scripts.py` passed with
`shellcheck`, and warm `--changed` alternation verified `0` upstream compiles. Hosted CI watching
after push.

