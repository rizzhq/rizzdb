# Phase 30a log

Spec: [phase-30a-review-defects.md](../phase-30a-review-defects.md). Every claim here rests on
**local checks only** until GitHub Actions starts jobs again (row 81).

## Implementation notes

- **2026-11-27, inputs.** The spec was written from a read-only pass over the 22 triage rows
  on `03e8871` (where each finding is now, whether it still holds, the smallest scenario).
  Every row still holds except lines 124 (confirmed, but no test is weakened: coverage is
  missing) and 125 (not a defect: no published root holds two entries with one key, sequence
  and timestamp). One engine defect was found on the way (item 17).
- **2026-11-27, items 1–5 (implementer).** Local checks only. Before each commit: `fmt`, both
  clippy lines, `check-disallowed.sh`, `nextest --profile ci` (1 283 to 1 290 tests, all
  passed each time). Pre-fix failures were taken on the working tree with the test in place
  and the fix absent (the parent's code).
  - **Item 2** (`c268f22`). The writers on the create path, from the code: `Vfs::lock`
    (`LOCK`), `SmallFileWriter::create` (`<1>.sys`, in place), `bootstrap`'s `vfs.create`
    (`MANIFEST-1`, in place), `WalWriter::create_with` → `new_segment` (`wal-<ts>.log`, in
    place, plain or preallocated) and `SpareMaker::make` (`wal-spare-<n:020>.spare`, in place;
    a rollover renames it to a segment name). None uses a temporary name, so the allow-list
    has no `.tmp` entry; `checkpoint_name(0)` stays (an older binary's empty checkpoint). Any
    manifest number and any data-less segment name are accepted (`holds_data` has already
    refused data). The check runs after the `DatabaseExists` checks, before any removal.
    Tests: `bootstrap_refuses_a_foreign_file_and_deletes_nothing` (six foreign names, near
    misses of the shapes among them; directory byte for byte) failed with
    `notes.txt: bootstrap succeeded`; `create_refuses_a_foreign_file_and_deletes_nothing`
    (nexdb-txn, beside an interrupted create's leftovers) failed with `create succeeded`;
    `bootstrap_removes_each_leftover_shape_of_an_interrupted_create` (nine cases, one per
    shape) passes before and after. ADR 0038 amended. Lines: production +21 code (+45 with
    docs) against 20; tests +141 against 40.
  - **Item 3** (`03d7648`). `create_dir_durable` is a private function of `vfs.rs` (the test
    is a unit test there). To fail at run time rather than at compile time, the seam was added
    first with the unfixed behaviour (create only, the closure ignored) and `StdVfs::new`
    calling it; `create_dir_durable_syncs_each_created_directory_s_parent` then failed with
    `left: [] right: [<root>/a/b, <root>/a, <root>]` ("one sync per created directory's
    parent, deepest first"). The test also covers an existing directory (no sync) and a
    failing sync (an error). A relative path's top directory syncs `.`. Lines: production
    +24 code (+36 with docs) against 15; test +30 against 25.
  - **Item 4: stopped at "verify first".** One caller's write can be a no-op there. The
    full-state driver (`nexdb_log::testing::recover_full_state`, `MirroredDurable`) runs
    `checkpointer.write(&state)` when `torn_tail` is set, and `write_from_with` returns `false`
    without writing when the chosen manifest's `checkpoint_ts` and `min_replay_from` are both
    already `visible_ts` (a torn tail with nothing replayed). Without a lease extension the
    checkpointer is then not durable, so `covered` is false. A temporary check
    (`report.torn_tail && !covered` → `Unsupported`) in `finish`, run over `nexdb-log` and
    `nexdb-txn` (`--profile ci`, 893 tests): 4 failures, all `nexdb-log::recovery_v2` through
    the full-state driver (`a_segment_of_another_format_is_refused_under_a_manifest`,
    `crash_during_the_runtime_orphan_scan`, `recovery_matrix_crash_at_every_operation`,
    `a_full_state_recovery_releases_persisted_derived_entries`), each `Unsupported` from
    `finish`; none in `nexdb-txn`. The engine's write (`write_and_install` whenever `needed`)
    always installs an edit (a `Checkpoint` op at least), and in recovery no LSM ticket keeps
    the WAL (`storage_started()` is false), so the engine's path is covered. The check was
    removed again by re-editing; no commit. Not fixed, for the coordinator.
  - **Item 4, after decision-log row 108** (`fc3a26a`). The rule stays; the lax caller
    changes. `finish` returns `Unsupported` ("a recovery of a torn tail must install a
    manifest at the recovered state before the next segment") when `report.torn_tail` is set
    and `covered` is false, before the next segment is created; `covered` is unchanged. The
    full-state driver now calls `Checkpointer::extend_lease(FILE_ID_LEASE)` (the existing
    public install that rolls a loaded manifest to one this process synced) when the tail is
    torn and the checkpointer is not durable after its write, and passes that to `finish` as
    a written manifest; `report.checkpointed` is unchanged. No new API. Why: a loaded manifest
    is not known durable; if a later crash lost it, recovery would fall back to an older
    manifest that needs the torn segment, by then not the last one and refused as corrupted.
    Tests: `finish_refuses_a_torn_tail_its_manifest_does_not_cover` (fixture at 10 with a torn
    tail, `plan` → lease → `replay` → `finish` without the write) failed before the fix with
    `finish returned Ok; the next open: Err(WalCorrupted { file: "wal-00000000000000000015.log",
    offset: 274, reason: "invalid frame" })`;
    `a_full_state_recovery_of_a_torn_tail_with_nothing_replayed_makes_its_manifest_durable`
    failed with `empty database: the manifest is not durable` (its second case, a fixture at
    17, passed before too: replay bytes there make the pre-replay lease install). The four
    tests that failed under the bare check pass with their assertions unchanged. The hazard
    itself is not shown on the old driver: `SimVfs` cannot make a loaded manifest non-durable
    in these fixtures (the fixture writer and `create` sync the manifest's bytes and the
    directory, and `finish`'s fresh segment syncs the directory again), so no crash after the
    first recovery loses it; only a hand-built directory with an older manifest beside an
    unsynced newer one could, which would test the fixture more than the driver. Lines:
    production +13 code lines in two files (+28 with comments and docs) against 5; tests +75
    against 30. Checks: the per-push set (`nextest --profile ci` 1 292 of 1 292), then
    `cargo nextest run -p nexdb-log -p nexdb-txn` (default profile) 927 of 927 (8 slow, run
    beside the campaign) and `scripts/crash-campaign.sh 51` (seeds 51–100) 300 of 300, 618 s.
  - **Item 5** (`b145cf2`). The cleanup is a function `remove_created`. The barrier stops the
    cleanup only when the first name removed is the manifest (`parse_manifest_name`): when the
    backup failed before the manifest, no manifest can survive, so the data files are removed
    as before. One addition the spec does not name: a manifest whose `create` failed is not
    there, so its failed `remove` counts as removed (`exists` afterwards, the pattern of
    `remove_tolerant`); otherwise such a failure would now leave every data file behind,
    which "Contract changes" does not list. Tests (wrapper `FailingDest` over `SimVfs`):
    `a_backup_whose_manifest_cannot_be_removed_leaves_its_files` (the manifest's `sync_dir`
    and its `remove` fail) failed with `CheckpointCorrupted { file:
    "00000000000000000009.sys", reason: "file missing" }`;
    `a_backup_cleanup_whose_barrier_fails_never_leaves_a_manifest_without_its_files` (every
    `sync_dir` from the manifest's on fails, so the cleanup's barrier too; then 200 crash
    seeds) failed with `seed 5: a manifest without its files: Io { op: "open_read", file:
    "00000000000000000004.run", message: "not found" }`. The spec's second wrapper "fails the
    `sync_dir` after" the removal; failing that one alone lets the cleanup's last `sync_dir`
    make every removal durable, and no crash shows the defect, so the wrapper fails every
    later one. ADR 0040 amended. Lines: production +21 −15 code against 8; tests +128 against 100.
  - **Item 1** (`ce5bc28`). The reviewer's tests adapted: `rev_exhaustive_edges` became
    `select_i64_equals_decode_on_structural_chunks_of_every_width` (all widths 0–64, 12 bases,
    four lengths, four delta kinds, 8 bound pairs per chunk of which 6 random, seeded from
    `NEXDB_SEED`; 1.1 s in debug instead of 361 pairs at 13 lengths); the tail of
    `rev_corrupt_inputs` became `select_i64_checks_the_values_it_drops` and
    `select_i64_abandons_the_fused_check_after_a_gap` (the latter also compares the check with
    `decode_range`'s after a gap). `rev_random_types_and_slices` was not taken (not among the
    three). Mutants applied in the working tree, the test run alone, the file restored from
    its saved text: M13 → `select_i64_abandons_the_fused_check_after_a_gap` failed (`FusedCheck
    { next: 3, alive: true, … }`); M16 → `select_i64_checks_the_values_it_drops` failed
    (``called `Result::unwrap_err()` on an `Ok` value``); M21 →
    `select_i64_equals_decode_on_structural_chunks_of_every_width` failed (`invalid column
    after an append: 2 values of Int64 but 3 validity flags`). The colscan case
    `a_slice_after_a_tombstone_takes_the_select_path` (nexdb-txn `colscan_tests`) fails under
    the reviewer's probe C9 (`REV-PROBE local slice on the select path`). The guard that went:
    `lo <= hi` (kept: `dlo <= dhi`, which also bounds `span = dhi − dlo`). Docs: the five
    comments (`encoding.rs` module and `FusedCheck`, `colscan.rs` module twice and `folded`)
    name `select_i64`; the select path's description in `emit_puts` says `n = R`, a bulk or a
    local slice. Lines: production 2 code (+1 guard line −2, plus docs) against 2; tests +276
    against 150.
  - **After the last code commit (`ce5bc28`):** `RUSTDOCFLAGS="-D warnings" cargo doc
    --workspace --no-deps` clean; `cargo nextest run -p nexdb-log -p nexdb-lsm` (default
    profile) 432 of 432 passed (3 slow); `scripts/crash-campaign.sh` (seeds 1–50, 300 runs)
    300 passed, 0 failed, 626 s. Not run: the rest of the full checks (whole-workspace default
    profile, doctests, release clippy, loom, tiny and column runs, bench build, each crate
    alone), `check-scripts.sh` (no script changed).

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
