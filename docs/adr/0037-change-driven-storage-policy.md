# 0037. A storage policy driven by change volume

- **Status:** Proposed (revised after the Phase 26 spec's review round 1, 2026-11-22)
- **Date:** 2026-11-22
- **Phase / spec:** [phase-26-operations-base](../specs/phase-26-operations-base.md) (Phase 26a)
- **Related:** amends ADR 0014 decisions 4 (level-0 compaction) and 9 (size- and age-based
  flushes) and ADR 0017's flushing bullet on acceptance; ADR 0018 (WAL retention); ADR 0022
  (persisted representations, already volume-driven); P1 exit criterion 5 and P2 exit
  criterion 6

## Context

P1 left criterion 5 ("write amplification follows change, not size") open at low rates: 58.4 ×
WAL-only at 100 commits/s. The engine of Phase 25 measures 56 × (`p25-post-1`, `wa-lsm-100`,
600 s on a 1 M-row table). Its run bytes are 42.7 × the WAL bytes:
- **all 10 flushes are age freezes** (`LsmConfig::max_memtable_age`, 60 s;
  `crates/nexdb-txn/src/storage.rs:417-428`), each writing a run of about 0.7 MB;
- **the level-0 score counts runs** (`crates/nexdb-lsm/src/compact.rs:112-127`, `runs /
  l0_trigger`). Every 4 small runs trigger an L0 merge, which rewrites the level-1 runs their keys
  overlap. With random keys, that is all of level 1: 249 MB of merges for about 2 MB of change.

The checkpoint task is already driven by WAL volume (`storage.rs:520-530`), and so are
representation files (`persist.rs:158-175`). The time rule and the count rule are what make write
cost follow the clock instead of the bytes changed.

ADR 0017's flushing bullet asks that memory retained only by pins older than 60 s be flushed.
ADR 0014 decision 9 met it with the age rule.

## Decision

1. **No storage decision reads the clock.**
   - `max_memtable_age` and the age rule are deleted.
   - An active memtable is frozen when it is full, by the budget rule (unchanged), or when the
     WAL appended since its first entry reaches `checkpoint_wal_bytes`, the **WAL-retention
     rule**. That rule bounds replay and WAL retention by volume.
   - The clock is still read for pin ages, stall timeouts and backoffs.
2. **Level 0 is merged into level 1 by bytes.** When level 0 holds at least `l0_trigger` runs,
   let `B0` be its bytes and `O` the bytes of the level-1 runs overlapping its key hull.
   - **L0 → L1** (today's merge or trivial move) if `O = 0`, `B0 × l0_overlap_ratio ≥ O`
     (default 1, confirmed by the phase's picker simulation), or level 0 holds
     `l0_stop − l0_trigger` runs (a cap that keeps it below the stall).
   - Otherwise a **tiered intra-L0 merge**: the newest contiguous group of at least `l0_trigger`
     runs whose largest is at most twice its smallest, merged into **one** level-0 run at the
     group's place. The output is never split at `run_target_bytes`. Today's drop rule applies:
     tombstones are kept unless no older run overlaps their range.
   - **GC push-downs from level 0** happen only as L0 → L1 merges that the rule above allows. A
     tombstone-heavy run is never re-merged within level 0, which would keep its tombstones and
     loop.
   - **Termination:** `(Σ over entries of (LEVELS − level), number of level-0 runs)` decreases
     lexicographically at every step without new writes.

   `l0_stop` and the write stall are unchanged.
3. **ADR 0017's flushing bullet** becomes: memory retained by pins is bounded by the write buffer
   and its budget rule, not by pin age. A quiet table's memtable under a long pin is frozen by the
   WAL-retention rule or the budget rule.
4. **The tests of the decision:**
   - **Clock independence:** the same commit sequence, driven deterministically and holding no
     pin across commits (pin ages read the clock), writes byte-identical run, system, index and
     manifest totals whether the simulated clock advances 1 ms or 1 s per commit.
   - **Cost:** a picker simulation reports bytes rewritten per flushed byte for flushes of 0.5–16
     MB. It must be at most 6 at every size, and it chooses the ratio.

## Alternatives considered

- **Keep the age rule with a longer age** (for example 10 min). The cost still scales with time
  at low rates, and only the crossover moves.
- **Byte-based level-0 trigger without intra-L0 merges.** Small runs would pile up to `l0_stop`
  and stall writes at low rates, or reads would check dozens of runs.
- **Intra-L0 merges of every level-0 run** (the first draft). Each merge rewrites the growing run
  every `l0_trigger − 1` flushes, which is quadratic in `O / f`: ≈ 7.8 rewrites per flushed byte
  for 0.7 MB flushes against 32 MiB, plus ≈ 2 at L0 → L1. Tiered groups rewrite each byte once per
  tier.
- **A larger `l0_overlap_ratio`** (4). With merge-all it was better for small flushes (≈ 6.8
  against ≈ 9.8). With tiered groups the model puts it at ≈ 7, 6, 5 and 3–5 rewrites per byte
  for 0.5, 2, 8 and 16 MB flushes, against ≈ 5, 4, 2–3 and 1.5 at ratio 1.
- **Tiered compaction for level 0 and level 1.** It is a different policy for the whole tree,
  with more space amplification and a new picker. That is out of proportion for this problem.

## Consequences

- Write cost per changed byte no longer depends on the commit rate. P2 criterion 6 becomes a
  question of the protocol that measures it (the Phase 26 spec, open question 1), not of the
  policy.
- Level 0 can hold up to level 1's overlap in up to `l0_stop − l0_trigger` tiered runs. Point
  reads check them behind Bloom filters, and scans merge them. The phase gates both, on an
  equal-work run and on an unsettled `lsm-reads` variant.
- Tests that relied on age freezes under a `SimClock` are rewired to the WAL-retention rule.
- Replay after a crash is bounded by `checkpoint_wal_bytes` plus a segment, without the earlier
  "plus at most `max_memtable_age` of commits" term (`checkpoint_capture.rs:40-50`).
- Revisit with the fd bound (P2 decision log row 33(d), P3): coalescing small runs on trivial
  moves is the same kind of rule for deeper levels.
