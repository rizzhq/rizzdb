---
id: ISS-fb58
title: "Fix non-contiguous L1 compaction overlap in compact_all and add L1 compaction invariants"
status: done
priority: P1
milestone: MS-0028
depends: []
created: 2026-12-12
closed: 2026-12-12
---

# ISS-fb58 — Fix non-contiguous L1 compaction overlap in compact_all and add L1 compaction invariants

## Goal

Finding 10 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Running `COMPACT`
on a healthy table after several small `CHECKPOINT`s and an `UPDATE` fails with
`XX000 checkpoint MANIFEST ... corrupted: level 1: runs not sorted by key or overlapping`, because
`compact_all` (`crates/rizzdb-txn/src/lsm/compact.rs`) selects a non-contiguous subset of level-1
runs and merges them into one output run that overlaps the skipped intermediate run.

Fix `compact_all` (and audit every compaction run-selection path in `lsm/compact.rs`) so level-≥1
compaction inputs are always contiguous key-range spans that preserve the non-overlapping invariant,
and add deterministic + randomized compaction-selection tests verifying manifest validity.

## Outcome

Fixed non-contiguous run selection in `Picker::rewrite` and enforced compaction span invariants across
`rizzdb-lsm`:

- **`Picker::rewrite` (`crates/rizzdb-lsm/src/compact.rs`):** Selects the contiguous span
  `runs[first..=last]` between the first and last matching runs so level-≥1 rewrites never merge
  around an intermediate run (eliminating L1 manifest overlap during `compact_all`) and level-0
  rewrites preserve newest-first source order while passing `runs[last + 1..]` as `older_l0` (so
  tombstones shadowing older L0 runs are never dropped).
- **`Compaction::step_inner` & `CompactionPlan::new` (`crates/rizzdb-lsm/src/compact.rs`):**
  Restricted GC output splitting to `level >= 1 && inputs.len() > 1` (preventing level-0 GC
  rewrites from emitting multiple L0 runs) and added `#[cfg(debug_assertions)]` checks in
  `CompactionPlan::new` enforcing non-empty contiguous `inputs`, contiguous `overlaps`, and exact
  `older_l0` suffixes for in-place L0 plans.
- **Verification:** Independent fresh-agent review (`Compaction & Manifest Reviewer`) audited all
  pickers, `compact_all`, `LevelEdit::apply`, and `step_inner` with zero findings. Added
  `picker_rewrite_non_contiguous_l1_and_l0_preserves_shape_and_tombstones` (exhaustive over all 31
  non-empty 5-run L1 subsets + L0 tombstone retention) and
  `sql_compact_after_multiple_checkpoints_and_middle_update_preserves_manifest` (verified on both
  `row` and `column` storage, including under `RIZZDB_LSM_TINY=1`, plus `rizzdb-lsm::diff`).
  `scripts/check-closeout.py --pre-push` (1,495/1,495 tests) passed.

