---
id: IS-dk7q
title: "Tighten xtask memory/VFS/mem-bounded guardrails and add core parser fuzzer and MemoryManager Loom model"
status: planned
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-25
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
