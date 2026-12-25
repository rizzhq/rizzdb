---
id: IS-dk7q
title: "Tighten xtask memory/VFS/mem-bounded guardrails and add core parser fuzzer and MemoryManager Loom model"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-25
adrs: [ADR-0113]
closed: 2026-12-25
---

# IS-dk7q — Tighten xtask memory/VFS/mem-bounded guardrails and add core parser fuzzer and MemoryManager Loom model

## Goal

Close the static-check and `core` verification blind spots that allowed memory-accounting and
FD-pooling bypasses to pass CI ([`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md),
systemic root causes A/C + Finding #11):

1. **Tighten `tools/xtask/src/lint/memory_rules.rs`:**
   - Ban `MemoryManager::new(...)` in production outside explicit engine/server initialization
     (matching `QueryMemoryPool::new`).
   - Flag non-constant `Vec`/`VecDeque`/`HashMap::with_capacity(...)` in data-path crates unless
     using `Tracked*`/`Accounting*` or carrying a justified `// mem-bounded:` marker.
2. **Tighten `tools/xtask/src/health.rs` ratchet (`health-baseline.json`):**
   - Ratchet `direct_vfs_handles` per subsystem so raw `vfs.open_read()` leaks outside `FilePool`
     cannot grow silently.
   - Ratchet the count of `// mem-bounded:` escape-hatch markers so lints cannot be silenced by
     slapping unverified comments onto unbounded collections.
3. **Close `core` oracle blind spots (Finding #11):**
   - Add a dedicated libFuzzer target (`fuzz/fuzz_targets/core_parsers.rs`) covering `JsonTape`,
     `Decimal`/temporal/PG binary decoders, and `ArrayVal::parse_pg_text` (wired into `fuzz-smoke`).
   - Add a Loom concurrency model for `MemoryManager` CAS + reclaim races.

## References

- `docs/records/reviews/2026-12-25-bars-baseline.md` (Finding #11 & systemic lint gaps).

## Outcome

- **Static memory-accounting guardrails (`ADR-0113` amendment, `tools/xtask/src/lint/memory_rules.rs`):**
  - Extended `memory_method_bans` to ban `MemoryManager::new(...)` in production (allowlisted only
    for the standalone offline verifier `crates/rizzdb-txn/src/verify/offline.rs`), and replaced the
    throwaway `MemoryManager::new(256 MiB)` in `crates/rizzdb-txn/src/verify/cross.rs` with the
    engine's `&self.lsm_env.memory`.
  - Added the `unbounded_with_capacity` AST rule across all data-path crates
    (`rizzdb-{exec,lsm,txn,store,index,server}`), flagging non-constant
    `Vec`/`VecDeque`/`HashMap::with_capacity(...)` unless explicitly clamped (`.min`/`.clamp`),
    linearly sized by resident `.len()`, using `Tracked*`/`Accounting*`, or carrying an audited
    `// mem-bounded:` marker. Hardened all 102 existing call sites (including wire-decoded counts in
    `rizzdb-server/src/protocol/extended.rs` and on-disk segment counts in
    `rizzdb-index/src/segment/{bitmap,json_bitmap,fulltext/*}` and `rizzdb-lsm/src/run/block.rs`)
    with explicit bounds and **zero** new `// mem-bounded:` markers.
  - Added fixture `tests/fixtures/memory/with_capacity.rs`, expanded `tests/fixtures/memory/methods.rs`,
    and wired both into `cargo xtask check-disallowed` and `cargo test -p xtask` (30/30 tests passing).
- **Structural health ratchets (`tools/xtask/src/health.rs`, `docs/project/health-baseline.json`):**
  - Added production-only `// mem-bounded:` counting (`mem_bounded`) and extended
    `docs/project/health-baseline.json` + `evaluate_ratchet` to reject any per-subsystem growth in
    `direct_vfs_handles` or `mem_bounded`. Pointed `core`'s `fuzz` oracle path to
    `fuzz/fuzz_targets/core_parsers.rs`.
- **`core` parser fuzzer & `MemoryManager` Loom models (Finding #11):**
  - Added `fuzz_core_parsers` and `seed_corpus_core_parsers` in `crates/rizzdb-txn/src/testing/fuzz.rs`,
    committed baseline seeds in `fuzz/corpus/core_parsers/`, created `fuzz/fuzz_targets/core_parsers.rs`
    (registered in `fuzz/Cargo.toml`, `scripts/fuzz-smoke.py`, and `.github/workflows/fuzz-weekly.yml`),
    and added `fuzz_corpus_core_parsers_replay_and_mutations` (382,592 execs in 2.00s under
    `--profile release-checked`, zero panics/OOMs).
  - Added `loom_reclaim_soft_limit_mutual_exclusion_and_admission` and
    `loom_try_claim_total_budget_rollback_and_consumer_fair_budget` in
    `crates/rizzdb-core/src/memory/mod.rs` (all 9/9 `rizzdb-core` Loom models pass exhaustively in
    3.52s under `--cfg loom --release`).
- Verified `scripts/check-scripts.py`, `cargo check --manifest-path fuzz/Cargo.toml --bins`,
  `scripts/records.py check`, and full `scripts/check-closeout.py --pre-push`.
