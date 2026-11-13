# P1 decision log (delegation of 2026-11-13)

The user delegated the rest of P1 on 2026-11-13 ("continue until the whole plan is done; decide
by your own judgment and note the decisions; we review them together at the end"). Every
decision taken by agent judgment under this delegation is listed here, one row each, with where
it is recorded in detail. Decisions of the earlier delegation (2026-11-02) stay in the specs
and are collected by the Phase 17 review brief.

| # | Date | Phase / item | Decision | Why | Recorded in |
| --- | --- | --- | --- | --- | --- |
| 1 | 2026-11-13 | process | Commits go to the session branch `claude/upbeat-dirac-cgyjv0`, not to `main` as `AGENTS.md` says | The cloud session may push only to its branch; `main` is merged by the user | this log |
| 2 | 2026-11-13 | 14 / 7 | The build stage's 63 MiB against the ≈ 47 MiB estimate is a miss of the estimate's base (the block cache, 32 MiB, filled by the builds' full scans), not of criterion 6; no spec amendment, the phase continues | The representation share (≈ 11 MiB) matches its 13.4 MiB estimate; margin to the ceiling ≥ 97 MiB at the build, ≥ 37 MiB at the workload maximum | Phase 14 spec, implementation notes, item 7 |
| 3 | 2026-11-13 | 14 / 7 | The 4× run takes one checkpoint after the build stage | A run shorter than one checkpoint-task cycle would reopen without persisted entries and could not check criterion 6's "the reopen loads both" | Phase 14 spec, implementation notes, item 7 |
| 4 | 2026-11-13 | 14 / 7 review | The third reader's index lookups check completeness only for keys their first lookup named; the exact check stays in the writer-free verification | An exact concurrent check needs the per-version key set from the digest at a snapshot (a full digest pass per lookup) | Phase 14 spec, Review log, item 7 L3 |
| 5 | 2026-11-13 | 14 / 7 review | The verification keeps reading a whole index value (≈ 35 MiB for `ver = 1`) instead of adding a ranged index lookup to the engine | Measured 55 MiB against a 160 MiB ceiling; a ranged lookup only for the harness is out of Phase 14's scope | Phase 14 spec, Review log, item 7 L6 |
| 6 | 2026-11-13 | 14 / 8 | The LSM crash loop checkpoints with probability 0.03 per step (was 0.003); the reference loop keeps 0.003; the CI test's LSM seed moves 315 → 332 | At 0.003 only 2 of 20 recoveries found persisted representations, too few to test criterion 5's "loaded after every such recovery" | Phase 14 spec, implementation notes, item 8 |
| 7 | 2026-11-13 | 14 / 8 | The "13b database" of criterion 9 is written by the current engine with only kind 4 entries, not by a 13b binary | The kind 4 encoding is unchanged since 13b and item 3 already decodes a 13b manifest; checking in a binary fixture adds nothing the codec test lacks | Phase 14 spec, implementation notes, item 8 |
| 8 | 2026-11-13 | 14 / 8 | No new retention test in the campaign | Criterion 4a–4d are covered by items 3, 5a and 6 | Phase 14 spec, implementation notes, item 8 |
| 9 | 2026-11-13 | 14 / 8 review | The campaign's lack of an `A + 1` recovery is accepted; the CI seed and `checkpoint.rs` cover that path | Criterion 5 asks for 20/20 per seed, not both outcomes | Phase 14 spec, Review log, item 8 L2 |
