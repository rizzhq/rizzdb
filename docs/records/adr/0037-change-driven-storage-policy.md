---
id: ADR-0037
title: "A storage policy driven by change volume"
status: accepted
created: 2026-11-22
note: "(Phase 26a); amended by its implementation notes"
---

# ADR-0037 — A storage policy driven by change volume

- **Status:** Accepted (2026-11-22, with the Phase 26 spec; revised after the Phase 26 spec's review rounds 1–3, 2026-11-22)
- **Audit (2026-11-26):** Amended (implementation notes in this file; P2 decision log rows 43(c), 61). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Date:** 2026-11-22
- **Phase / spec:** [phase-26-operations-base](../archive/phases/phase-26-operations-base.md) (Phase 26a)
- **Related:** amends ADR-0014 decisions 4 (level-0 compaction) and 9 (size- and age-based
  flushes) and ADR-0017's flushing bullet on acceptance; ADR-0018 (WAL retention); ADR-0022
  (persisted representations, already volume-driven); P1 exit criterion 5 and P2 exit
  criterion 6

## Context

P1 left criterion 5 ("write amplification follows change, not size") open at low rates: 58.4 ×
WAL-only at 100 commits/s. The engine of Phase 25 measures 56 × (`p25-post-1`, `wa-lsm-100`,
600 s on a 1 M-row table). Its run bytes are 42.7 × the WAL bytes:
- **all 10 flushes are age freezes** (`LsmConfig::max_memtable_age`, 60 s;
  `crates/rizzdb-txn/src/storage.rs:417-428`), each writing a run of about 0.7 MB;
- **level-0 merges and push-downs rewrite level 1 for little change.** The level-0 score counts
  runs (`crates/rizzdb-lsm/src/compact.rs:112-127`, `runs / l0_trigger`), and tombstone-heavy
  level-0 runs are pushed down whenever no score is at least 1 (`compact.rs:20-24`). Each such
  step takes every L0 run plus the level-1 runs their keys overlap, which with random keys is
  all of level 1. Phase 25b's run (`p25b-post-1`) did 6 merges, 2 trivial moves and 6
  push-downs, 318 MB for about 2.5 MB of change; the push-downs carry about half of the bytes.

The checkpoint task is already driven by WAL volume (`storage.rs:520-530`), and so are
representation files (`persist.rs:158-175`). The time rule and the count rule are what make write
cost follow the clock instead of the bytes changed.

ADR-0017's flushing bullet asks that memory retained only by pins older than 60 s be flushed.
ADR-0014 decision 9 met it with the age rule.

## Decision

1. **No storage decision reads the clock.**
   - `max_memtable_age` and the age rule are deleted.
   - An active memtable is frozen when it is full, by the budget rule (unchanged), or when the
     WAL appended since its first entry reaches `checkpoint_wal_bytes`, the **WAL-retention
     rule**. That rule bounds replay and WAL retention by volume.
   - The clock is still read for pin ages, stall timeouts and backoffs.
2. **Level 0 is merged into level 1 by bytes.** Let `n` be level 0's run count, `B0` its bytes
   and `O` the bytes of the level-1 runs overlapping its key hull.
   - **L0 → L1** (today's merge or trivial move) when `O = 0`, or `n ≥ l0_trigger` and
     `B0 × l0_overlap_ratio ≥ O`. The default ratio is **not fixed here**. A pre-registered
     selection on the real picker chooses it from {1, 2, 4}: the lowest maximum cost over every
     gated case and seed, with ratios within 5 % tied and the smaller winning. Only this rule
     merges into level 1, so an L0 → L1 merge costs at most `1 + l0_overlap_ratio` per level-0
     byte.
   - Otherwise, when `n ≥ l0_trigger`, a **tiered intra-L0 merge**: from the newest start whose
     contiguous group of at least `l0_trigger` runs has its largest at most 4 × its smallest,
     the maximal such group is merged into **one** level-0 run at its place. The output is never
     split at `run_target_bytes`. Today's drop rule applies: tombstones are kept unless no older
     run overlaps their range.
   - **Cap:** at `l0_stop − 2` runs with no group, the adjacent pair with the smallest sum is
     merged within level 0, into one run that is never split. The drop rule counts the older
     level-0 runs outside the pair. After its steps level 0 holds at most `l0_stop − 2` runs.
     Flushes that land during a long compaction can still reach the stall, which remains the
     backstop.
   - **GC push-downs from level 0** happen as part of an L0 → L1 merge the byte rule allows,
     or when the tree is **idle by volume** and within a cost limit.
     - **Idle:** this tree's part of the memtables holds no entry (work item 9's traffic flag,
       kept, with its trivial-move exception), and there has been no write into or run-writing
       flush of this tree for `checkpoint_wal_bytes` (C) of global WAL. The mark is in memory
       and resets at open.
     - **Cost limit:** the WAL appended since the tree's previous idle push-down is at least
       `max(C, 4 × (B0 + O))`.

     A trickle-written tree is therefore not idle. A tree that keeps flushing never pushes down
     outside the byte rule. A tombstone-heavy run is never re-merged within level 0, which would
     keep its tombstones and loop.
   - **Picker priority:** level 0's score is `B0 × r / O` under the byte rule, `n / l0_trigger`
     with a group or at the cap, and 0 otherwise, so level 0 without a group blocks neither
     deeper levels nor GC.
   - **Termination:** `(Σ over entries of (LEVELS − level), number of level-0 runs)` decreases
     lexicographically at every step without new writes.

   `l0_stop` and the write stall are unchanged.
3. **ADR-0017's flushing bullet** becomes: memory retained by pins is bounded by the write buffer
   and its budget rule, not by pin age. A quiet table's memtable under a long pin is frozen by the
   WAL-retention rule or the budget rule.
4. **The tests of the decision:**
   - **Clock independence:** the same commit sequence, driven deterministically and holding no
     pin across commits (pin ages read the clock), writes byte-identical run, system, index and
     manifest totals whether the simulated clock advances 1 ms or 1 s per commit.
   - **Cost:** a simulation over the real picker reports bytes rewritten per flushed byte
     (intra-L0 plus L0 → L1 output bytes) as a distribution over 10 seeds.
     - It covers uniform and varying flushes of 64 KiB to 16 MB, each case run to 50 × `O`
       flushed bytes, against a fixed level-1 overlap of 32, 40 and 48 MiB.
     - The chosen ratio's maximum must be at most 8; otherwise the phase stops for a decision.
     - Adversarial size streams cost about `log2(O / f)` and are reported, not gated. Below
       64 KiB the cost grows with `log(O / f)`.
   - **Reclamation:** a table whose rows were all deleted reclaims its space once it has been
     idle for `checkpoint_wal_bytes` of WAL. A table written once per 1.05 C makes no idle
     push-down.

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
  against ≈ 9.8). With tiered groups and the pair-merge cap, the draft simulation puts it at
  ≈ 7.6, 7.1, 6.2 and 4.0 rewrites per byte for 64 KiB, 256 KiB, 512 KiB and 2 MB flushes,
  against ≈ 6.0, 4.7, 4.5 and 3.3 at ratio 1. All ratios give ≈ 2.1 and 1.5 at 8 and 16 MB, since
  four such runs already reach `O`.
- **An L0 → L1 merge forced at a run-count cap** (round 1). With small flushes it fires every
  time at a small `B0`, at a cost of `1 + O / B0`: ≈ 13.9 rewrites per byte at 64 KiB, and 32 with
  varying sizes.
- **Push-downs from level 0 only under the byte rule.** A quiet tree would then keep its
  tombstones in level 0 forever. The idle rule restores reclamation without a clock.
- **Tiered compaction for level 0 and level 1.** It is a different policy for the whole tree,
  with more space amplification and a new picker. That is out of proportion for this problem.

## Consequences

- Write cost per changed byte no longer depends on the commit rate. P2 criterion 6 becomes a
  question of the protocol that measures it (the Phase 26 spec, open question 1), not of the
  policy.
- Level 0 can hold up to `max(O / l0_overlap_ratio, l0_trigger × f)` bytes, about 2 × level 1's
  overlap with 16 MB flushes, in at most `l0_stop − 2` runs plus in-flight flushes. Point reads
  check them behind Bloom filters, and scans merge them. The phase gates both, on an equal-work
  run and on an unsettled `lsm-reads` variant.
- Tombstones stay in level 0 longer than today: until an allowed L0 → L1 merge or an idle
  interval. A fully idle database reclaims at its next writes or an explicit flushing
  checkpoint or compaction.
- Tests that relied on age freezes under a `SimClock` are rewired to the WAL-retention rule.
- Replay after a crash is bounded by `checkpoint_wal_bytes` plus a segment, without the earlier
  "plus at most `max_memtable_age` of commits" term (`checkpoint_capture.rs:40-50`).
- Revisit with the fd bound (P2 decision log row 33(d), P3): coalescing small runs on trivial
  moves is the same kind of rule for deeper levels.

## Implementation note (Phase 26 item 26a/4, 2026-11-23)

The pre-registered selection ran on the picker's own level-0 rules
(`crates/rizzdb-lsm/tests/l0_policy.rs`, `l0_cost_per_flushed_byte`; spec implementation note
27). The maximum bytes rewritten per flushed byte over every gated case and seed is 7.754 at
ratio 1, **7.369 at ratio 2** and 8.698 at ratio 4. Ratio 1 is more than 5 % above ratio 2, so
the default `l0_overlap_ratio` is **2**. Its maximum is at most 8, so the gate passes. The three
adversarial streams cost 6.2–9.4 rewrites per byte at ratio 2 (6.2–10.5 over the three ratios;
reported, not gated). Decisions 1 to 3 are recorded in ADR-0014 (decisions 4 and 9) and ADR
0017 (the flushing bullet) as amendment notes there.

## Implementation note (Phase 26 item 26a/4 follow-up, 2026-11-23)

The consequence "a fully idle database reclaims at … an explicit flushing checkpoint" did not
hold: `checkpoint_flushing`'s own flushes reset the trees' idle marks, so rule 4's idle
push-down never followed it. An explicit `checkpoint_flushing` now marks every tree without
traffic **explicitly idle**: idle without the volume interval and the cost limit, until the
tree's next run-writing flush, its next write, or its next idle push-down from level 0, which
consumes the mark (one cost-limit-free push-down per call and quiet tree). The checkpoint task's
plain checkpoints do not mark, so the gated write-cost paths are unchanged; the index build's
internal flushing checkpoint counts (rare, at most one push-down per quiet tree). Spec
implementation note 70.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- The default `l0_overlap_ratio` is 2 (`DEFAULT_L0_OVERLAP_RATIO`); `checkpoint_flushing` marks quiet trees explicitly idle (the two implementation notes below).
- Accepted side effect: the larger memtables raise point-read p50 to 1.261 × (rows 43(c), 61; P4 Phase 34).
