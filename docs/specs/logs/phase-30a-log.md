# Phase 30a log

Spec: [phase-30a-review-defects.md](../phase-30a-review-defects.md). Every claim here rests on
**local checks only** until GitHub Actions starts jobs again (row 81).

## Implementation notes

- **2026-11-27, inputs.** The spec was written from a read-only pass over the 22 triage rows
  on `03e8871` (where each finding is now, whether it still holds, the smallest scenario).
  Every row still holds except lines 124 (confirmed, but no test is weakened: coverage is
  missing) and 125 (not a defect: no published root holds two entries with one key, sequence
  and timestamp). One engine defect was found on the way (item 17).

## Review log

**Spec review, round 1 (coordinator, 2026-11-27).** Items 2 and 4 read against the code.
Item 2: an interrupted `create` can also leave temporary names; the allow-list is taken from
the writers, one test case each. Item 4: both callers persist whenever `torn_tail` is set,
and `covered` already requires a manifest this process made durable, so the check is the
truncation case's condition; the "verify first" narrowed to "no caller's write can be a
no-op there".

**Spec review, round 2 (coordinator, 2026-11-27).** After the review of `0766432`: item 1
becomes its test-adequacy findings. No further change. Approved (row 107).

**Item 1: `ultra` review of `0766432`** (fresh agent, 2026-11-27, code at `03e8871`; the
commit's functions are unchanged since, except `625b9cf`'s accessor rename). **No defect:**
no wrong result, no panic or out-of-bounds read on input from disk, no skipped check.
`select_i64` equals decode-then-filter (result or error text, kept offsets, values, validity
and fused-check state after every slice) on about 121 000 hand-built structural chunks:
widths 0 to 64, bases at 0, around the bias point and up to `u64::MAX`, canonical and
corrupt (37 657 corrupt), four `i64` types, random slices and gaps. Kept and dropped values
pass the same G7 and G12 checks before the filter runs. 29 mutants: 25 killed by the
existing suite, 2 equivalent (two guards that imply each other), 2 survive. The
`code-review` skill at `max` again made one pass (no correctness finding, four nits, all
reproduced). Not run by the reviewer: the whole workspace suite, tiny and column runs,
loom, release.

| # | Severity | Finding | Resolution |
| --- | --- | --- | --- |
| 1 | minor | No test in `nexdb-lsm` or `nexdb-txn` fails when `select_i64` keeps the fused check alive across a gap (`begin` → `alive`); only a `nexdb-bench` harness test does | Item 1: the reviewer's test, and a colscan case |
| 2 | nit | The select path is described as "a bulk slice"; the condition is `n == r.len()`, which local slices meet too. A slice after a tombstone on that path runs in no fast-tier test | Item 1: the docs; a colscan case |
| 3 | nit | Three `proptest!` blocks in `encoding/tests.rs` ignore `NEXDB_SEED` | Item 1 |
| 4 | nit | Five doc comments list the folders of the fused check without `select_i64` | Item 1 |
| 5 | nit | Two guards in `select_i64` imply each other; appending to a non-empty `kept` is untested (mutant M21 survives) | Item 1: one guard; the append contract tested |
| 6 | nit | The property test uses encoder-made chunks only; no test plants G7 or G12 at a dropped value; `decode_range`'s fast path has no G12 test of its own in `nexdb-lsm` | Item 1: the reviewer's planted-violation and structural tests |
