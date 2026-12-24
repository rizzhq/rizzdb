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
    (rizzdb-txn, beside an interrupted create's leftovers) failed with `create succeeded`;
    `bootstrap_removes_each_leftover_shape_of_an_interrupted_create` (nine cases, one per
    shape) passes before and after. ADR-0038 amended. Lines: production +21 code (+45 with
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
    full-state driver (`rizzdb_log::testing::recover_full_state`, `MirroredDurable`) runs
    `checkpointer.write(&state)` when `torn_tail` is set, and `write_from_with` returns `false`
    without writing when the chosen manifest's `checkpoint_ts` and `min_replay_from` are both
    already `visible_ts` (a torn tail with nothing replayed). Without a lease extension the
    checkpointer is then not durable, so `covered` is false. A temporary check
    (`report.torn_tail && !covered` → `Unsupported`) in `finish`, run over `rizzdb-log` and
    `rizzdb-txn` (`--profile ci`, 893 tests): 4 failures, all `rizzdb-log::recovery_v2` through
    the full-state driver (`a_segment_of_another_format_is_refused_under_a_manifest`,
    `crash_during_the_runtime_orphan_scan`, `recovery_matrix_crash_at_every_operation`,
    `a_full_state_recovery_releases_persisted_derived_entries`), each `Unsupported` from
    `finish`; none in `rizzdb-txn`. The engine's write (`write_and_install` whenever `needed`)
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
    `cargo nextest run -p rizzdb-log -p rizzdb-txn` (default profile) 927 of 927 (8 slow, run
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
    later one. ADR-0040 amended. Lines: production +21 −15 code against 8; tests +128 against 100.
  - **Item 1** (`ce5bc28`). The reviewer's tests adapted: `rev_exhaustive_edges` became
    `select_i64_equals_decode_on_structural_chunks_of_every_width` (all widths 0–64, 12 bases,
    four lengths, four delta kinds, 8 bound pairs per chunk of which 6 random, seeded from
    `RIZZDB_SEED`; 1.1 s in debug instead of 361 pairs at 13 lengths); the tail of
    `rev_corrupt_inputs` became `select_i64_checks_the_values_it_drops` and
    `select_i64_abandons_the_fused_check_after_a_gap` (the latter also compares the check with
    `decode_range`'s after a gap). `rev_random_types_and_slices` was not taken (not among the
    three). Mutants applied in the working tree, the test run alone, the file restored from
    its saved text: M13 → `select_i64_abandons_the_fused_check_after_a_gap` failed (`FusedCheck
    { next: 3, alive: true, … }`); M16 → `select_i64_checks_the_values_it_drops` failed
    (``called `Result::unwrap_err()` on an `Ok` value``); M21 →
    `select_i64_equals_decode_on_structural_chunks_of_every_width` failed (`invalid column
    after an append: 2 values of Int64 but 3 validity flags`). The colscan case
    `a_slice_after_a_tombstone_takes_the_select_path` (rizzdb-txn `colscan_tests`) fails under
    the reviewer's probe C9 (`REV-PROBE local slice on the select path`). The guard that went:
    `lo <= hi` (kept: `dlo <= dhi`, which also bounds `span = dhi − dlo`). Docs: the five
    comments (`encoding.rs` module and `FusedCheck`, `colscan.rs` module twice and `folded`)
    name `select_i64`; the select path's description in `emit_puts` says `n = R`, a bulk or a
    local slice. Lines: production 2 code (+1 guard line −2, plus docs) against 2; tests +276
    against 150.
  - **After the last code commit (`ce5bc28`):** `RUSTDOCFLAGS="-D warnings" cargo doc
    --workspace --no-deps` clean; `cargo nextest run -p rizzdb-log -p rizzdb-lsm` (default
    profile) 432 of 432 passed (3 slow); `scripts/crash-campaign.sh` (seeds 1–50, 300 runs)
    300 passed, 0 failed, 626 s. Not run: the rest of the full checks (whole-workspace default
    profile, doctests, release clippy, loom, tiny and column runs, bench build, each crate
    alone), `check-scripts.sh` (no script changed).
- **2026-11-27, items 6, 7, 8, 13, 16, 20 (implementer).** Local checks only. Before each
  commit: `fmt`, both clippy lines, `check-disallowed.sh`, `nextest --profile ci` (1 293 to
  1 300 tests; all passed except `eshop_paced_analytics_skips_above_its_capacity`, which
  failed in the runs before items 13 and 20 and passed alone each time). Pre-fix failures were
  taken on the working tree with the test in place and the fix absent.
  - **Item 6** (`853f29f`). `run_counted` compares `reader.table_def(plan.table)?` with
    `plan.def` first and returns `SchemaChanged { table }` on a difference; a dropped table
    returns the reader's own error. `run` is the only public entry point that executes a
    retained `Plan` (`execute`/`execute_traced` plan afresh and pass the same check; the
    streamed and one-batch inputs both start in `run_counted`; facets plan internally; there
    is no explain-analyze). Test: `a_retained_plan_is_refused_after_a_schema_change` (plans
    on the automatic, row and table-columns paths, drop and re-add `payload` with a default,
    each old plan in a new transaction; then a rename) failed with `left: Ok([[Null]]) right:
    Err(SchemaChanged { table: TableId(0) })`. Lines: production +3 code (+8 −2 with docs)
    against 6; test +61 against 30.
  - **Item 7** (`51e81c4`). `max_units(precision, scale) -> Option<i64>` is total (`None`
    for an invalid type) and `MAX_UNITS` names the 18-digit bound its other callers used;
    `admits` is `false` and `i64_range` `None` for an invalid type, so `Key::encode_typed`
    returns `TypeMismatch`. The other public pure functions that reached `POW10` out of
    bounds, found by following `admits` and `i64_range`: `Bands::new` (and `Bands::admits`,
    `IndexDef::validate`) and `ValueRange::validate` now return their errors through
    `admits`; `Value::try_from_physical` returns `None`; `ValueRange::i64_bounds` returned
    a sample `Value` of the type it built with `from_physical` (a debug assertion, and an
    invalid decimal value in release), so it is now `None` for an invalid type, as for a
    non-`I64` type; `avg_finish` indexed `POW10[scale]` and divides in `f64` above scale 18.
    Differs from the spec: `Column::push` keeps its documented debug check (`value is not a
    type`): it never reached `POW10` in release, and in debug it now panics with that
    message instead of the index error; the test pins both. Not fixed, reported: the
    `rizzdb-lsm` chunk functions (`ValueChunk::structural` and the FOR decode through
    `unpack_for`) take a `ColumnSpec` whose type the caller gives; with an invalid `Decimal`
    the decode now stops at `i64_range().expect("a FOR slot is of an I64 type")` instead of
    the index error (a type from a validated definition never does). Test:
    `an_invalid_decimal_type_panics_nowhere` (four invalid types: 19/0, 255/255, 0/0, 4/5)
    failed with `index out of bounds: the len is 19 but the index is 19`. Lines: production
    +32 −17 (about 15 code lines) against 5; test +50 against 10.
  - **Item 8** (`17cfd08`). `bitmap_positions()` is `&[]` for an ordered index;
    `bitmap_column() -> Option<&BitmapColumn>`. Its callers: five in `rizzdb-txn`
    `index/read.rs`, all behind `index_query` (which refuses an ordered index), `expect` a
    named reason (`BITMAP`); one became `position.column` (the same position, so the slot
    marker stays on its line); a test helper `expect`s. The other `bitmap_positions()[i]`
    sites are unchanged (guarded the same way). A hand-built `rizzdb_query::BitmapCond` is
    consumed by `run` (through `Scan::Bitmap`: the engine's existing `InvalidQuery`, "… is an
    ordered index, not a bitmap index"; no panic before either) and by the plan's `Display`,
    which panicked: `position_name` now prints `name[p]` for a position the index does not
    hold. Differs from the spec: planning never takes a `BitmapCond`, so "fails planning"
    became "fails where a plan consumes it". Left as is, reported: `BitmapCond::column()`
    (public) still panics for such a condition (now documented under `# Panics`): a
    non-panicking form would change its signature, which "Contract changes" does not list;
    the planner calls it only on conditions it built. Tests: `ordered_index_rules`
    (rizzdb-core: `bitmap_positions()` empty, `bitmap_column()` `None`) failed with `engine
    bug: index 0 is not a bitmap index` (run with the `bitmap_positions` line only, as the
    `Option` assertions do not compile on the parent);
    `a_bitmap_condition_over_an_ordered_index_is_an_error` failed with `engine bug: index 1
    is not a bitmap index`. Lines: production +27 −23 (about 10 code lines) against 10; tests
    +40 against 10.
  - **Item 13** (`5d0480a`). `unique_check(m, table, None, &row)` in `insert_as` (an insert:
    no current row). Test: `insert_as_checks_unique_indexes` (a tuple taken by an own insert,
    then by a committed row) failed with `left: Ok(()) right: Err(UniqueViolation { table:
    TableId(0), index: IndexId(0) })`. The only other user of `insert_as` is `rizzdb-txn`
    `tests/stress.rs` (4 tests, default profile, all passed); the model's suite 64 of 64.
    Lines: production 1 against 1; test +20 against 15.
  - **Item 16** (`3df3f45`). No new defect. `float_equality_and_order_agree_across_paths`
    (twelve `value` predicates: `= -0.0` and `= 0.0` find the stored 0.0 rows, `= NaN` and
    `>= NaN` the NaN row, `> +inf` the NaN row, `< NaN`, `<= -0.0`, `> -0.0`, `>= -inf`,
    `< +inf`, `= NULL` none, `<> NaN`) runs `check_all_paths` (auto, row, table-columns and,
    for the ten usable conjuncts, the ordered index on `value`, whose use explain confirms)
    against the model's evaluator, with the expected ids, on the reference, LSM and
    column-primary storages; every case agrees. Comments: the bitmap rule's and the
    residual's exclusions hold because a bitmap index holds index types only (the key types,
    ADR-0025 decision 3; `IndexDef::validate`); the ordered `keep` pushdown's is a
    conservative Phase 23 rule whose stated reason does not hold (canonical `F64` equality
    is the index's order, ADR-0010, ADR-0029 decision 2). No code change. Lines: production 0
    (+13 −8 comments) against 0; test +73 against 40.
  - **Item 20** (`03d9a29`). `pushdown_of` keeps the first usable conjunct's column and folds
    every usable conjunct on it with the existing `tighter`; when the fold is empty (lower
    above upper, or equal with a side `Excluded`) it keeps the first conjunct's range. The
    residual is unchanged (the whole filter). Tests:
    `a_two_sided_range_pushes_down_both_bounds` (ten filters including three contradictory
    sets, and the explain golden `TableColumnsScan items pushdown=value in (1.0, 5.0)` under
    the whole filter) failed with `left: Some(ValueRange { column: ColumnId(2), lower:
    Excluded(Float64(1.0)), upper: Unbounded })`;
    `a_two_sided_range_skips_groups_above_its_upper_bound` (column-primary, 16-entry groups,
    102 rows compacted) failed with `groups_total: 7, groups_skipped: 0` (expected 6);
    `two_sided_ranges_match_the_model_on_every_path` (1 458 ranges: nine points with −0.0,
    ±∞ and NaN, three lower and three upper operators, both conjunct orders, so equal,
    inverted and mixed bounds; plus a NULL literal and another column between; through
    `check_all_paths` on LSM, column-primary and the grouped engine) passed on the parent's
    planner and passes after. Lines: production +38 −20 (one function) against 20; tests +196
    against 25.
  - **After the last code commit (`03d9a29`):** `RUSTDOCFLAGS="-D warnings" cargo doc
    --workspace --no-deps` clean; `cargo test --doc --workspace` 1 passed, 0 failed (8
    crates); `cargo nextest run -p rizzdb-core -p rizzdb-query -p rizzdb-model` (default
    profile) 226 of 226; `RIZZDB_STORAGE=column cargo nextest run -p rizzdb-query` 75 of 75.
    Not run: the rest of the full checks (whole-workspace default profile, release clippy,
    loom, tiny run, the whole-workspace column run, bench build, each crate alone),
    `check-scripts.sh` (no script changed).
- **2026-11-27, items 9, 10, 11, 15, 17, 18, 19 (implementer).** Local checks only. Before
  each commit: `fmt`, both clippy lines, `check-disallowed.sh`, `nextest --profile ci` (1 303
  to 1 309 tests; all passed except `eshop_paced_analytics_skips_above_its_capacity` once, in
  the run before item 17, which passed alone and in a full re-run, 1 305 of 1 305). Item 9's
  run had item 10's unfixed seam and tests in the working tree (a superset; item 9's files were
  committed alone). The loom command after items 9, 11 and 17 and after the last commit: 43 of
  43 each time (3 `rizzdb-lsm`, 40 `rizzdb-txn`); item 10's code (`rizzdb-log`) has no loom model.
  Pre-fix failures were taken on the working tree with the test in place and the fix absent.
  - **Item 9** (`62ca9c6`). `ConflictTable::owed` counts entries recorded and not yet pruned
    (`record` adds what it pushed, `prune` subtracts what it popped);
    `ConflictTable::prune_budget(batch)` is `max(batch, owed)` and replaces the free function
    `prune_budget(batch, writes)`; the commit computes it before `prune_then_check_liveness`,
    whose order and loom model (budget passed directly) are unchanged. Test:
    `bulk_load_with_a_unique_index_keeps_conflict_table_bounded` (`tests/conflicts.rs`: 2 000
    inserts per commit with distinct `value`s under a unique ordered index on `value`, 10
    commits, the existing bound `2 × PER_COMMIT` on rows and keys) failed with `commit 1: 3000
    rows, 5000 keys`. The spec's "with one unique ordered index" became a second test beside
    `bulk_load_keeps_conflict_table_bounded` (which stays as is): `items_table`'s key is `id`
    and a unique index on it (or including it) is refused, so the new test writes distinct
    `value`s. For the coordinator: `owed` is the table's whole size, so (a) one commit after a
    long-held horizon prunes the whole backlog below it in the commit section (bounded by the
    table, no longer by the commit), and (b) `TestHooks::conflict_prune_batch` no longer lowers
    the engine's budget below what the table owes:
    `conflict_table_decides_like_p0_with_two_tables_and_small_prunes` still passes but no
    longer stops a prune inside a commit's entries (the unit tests `prune_is_bounded` and the
    loom model still do). Lines: production +18 −13 and +6 −6 (about 10 code lines, the unit
    test's 4 lines included) against 10; test +46 against 30.
  - **Item 10** (`5376a22`). `take_skip(&AtomicU64) -> bool` is one
    `try_update(Relaxed, Relaxed, |n| n.checked_sub(1))`: the pinned toolchain deprecates
    `fetch_update` under that name (`-D warnings` refuses it), a rename only. The seam was
    added first with the old load-then-`fetch_sub` inside it. Tests (`wal.rs` unit tests):
    `take_skip_takes_only_what_is_left` (0 and 1) passes before and after;
    `take_skip_never_underflows_under_two_callers` (two threads behind a `Barrier`, 10 000
    rounds, the counter never above its start, one skip per round) failed in 4 of 30 runs
    before the fix (the machine shared with another agent's build), with `round 3783:
    18446744073709551615 skips left` and three times `round 0: …`; after it 50 of 50. Lines:
    production +7 −2 against 5; tests +48 against 25.
  - **Item 11** (`dd1b570`). `checkpoint_step` takes the rank and `checkpoint_run` after the
    close gate, the due and backoff checks and the request's swap, then loads the mark, runs
    `checkpoint_holding_run(Plain)` (now `pub(crate)`) and restores the mark under it; the
    counters are updated under it too. A `testing` probe (`set_checkpoint_step_probe`, a
    `CheckpointHook` in a leaf mutex, run without it held) sits right before the mutex is
    taken, which on the parent's code is between the load and `checkpoint()`. Test:
    `a_checkpoint_before_a_failed_task_run_keeps_its_wal_mark` (`tests/lsm_storage.rs`,
    `SimClock`, threshold 4 KiB, WAL above it; the probe runs `checkpoint()`, commits one row
    so the task's run is no no-op, and arms a `Vfs` that fails `.sys` creations, the existing
    `FailRuns` given a suffix; after the failure, the backoff and three `maintain()` calls no
    task checkpoint may have run) failed with `no checkpoint below the threshold after the
    backoff`, `left: (1, 1)`, `right: (0, 1)`. Lines: production +11 −1 code in the step (+38
    with the `testing` seam and docs) against 15; test +61 −2 against 40.
  - **Item 17** (`a210ca6`). `backing_off` drops `rebuilds() > 0`: a registered
    representation whose `retry_at` is in the future backs off. Test:
    `wait_for_index_waits_out_the_backoff_of_an_attach_overflow` (`handover.rs` unit tests,
    `work_batch: 3`, `rebuild_backoff` 10 s on a `SimClock` that a ticker thread advances 1 ms
    per yield, a timeout of a simulated day) failed with `Index(IndexId(0)) cannot cover 7
    although maintenance is idle`; after the fix it covers and attaches (50 of 50 runs under
    the shared machine's load). Differs from the spec: the overflow is not forced through
    commits. The real index build (`SyncBuild` of a bitmap index) has no `before_attach` hook,
    so no public path queues commits between its attach attempts; the test calls
    `restart_after_overflow` on the index's control (the state an overflow leaves: Registered,
    `retry_at` set, no rebuild counted), and `LogBuild`, which has the hook, is not reached by
    `wait_for_index`. Lines: production 1 code line (+4 −4 with docs) against 3; test +47
    against 40.
  - **Item 15** (`2f3f082`). `index_rows` takes the index and, under
    `cfg!(debug_assertions)`, rebuilds the `OrderedIx` at the snapshot and asserts that each
    committed row's recomputed entry equals the entry read ("engine bug: an entry of ordered
    index … names row …, whose row at … has another entry"); own rows are not rechecked (their
    entries are computed from the images). `TestHooks::skip_index_tombstones` (with
    `EngineConfig::test_skip_index_tombstones`, `false` without `testing`) drops `old` from
    each delta that has a `new` in the commit's `prepare`; the reference authority's own delta
    check refuses such a commit in debug builds, so the test is on an LSM table. Test:
    `an_ordered_read_rechecks_the_entry_of_each_row` (`tests/ordered_indexes.rs`, debug only,
    `should_panic(expected = "engine bug")`; an update moves a row from team 5 to 9, a range
    over [0, 7)) failed with `panic did not contain expected string`, `panic message: "the read
    returned [(RowId(0), Row([Int64(1), Null, Int64(9), Null]))], a row whose team is 9"`.
    Besides the per-push set: `ordered_indexes`, `index_differential`, `differential` and
    `rizzdb-query`'s `query` under `RIZZDB_STORAGE=column` (91 of 91) and the first three under
    `RIZZDB_LSM_TINY=1` (62 of 62). Lines: production +18 −4 in `ordered.rs` and `txn.rs` (about
    15 code lines) plus the `testing` hook (+18) against 25; test +43 against 30.
  - **Item 18** (`66bb2f5`). `FaultyTable` forwards `supports_ordered_indexes`,
    `index_added`, `index_dropped`, `index_backfilled`, `index_is_backfilled`,
    `set_index_complete`, `index_complete`, and `index_probe` and `index_entries` with
    `check_read()` first. Tests: `ordered_index_reads_surface_the_read_error`
    (`tests/read_errors.rs`: a unique ordered index created empty on the faulted table, three
    rows; with faults on, `index_range`, `index_entries` and `get_by_unique` return the
    injected error on a read-write and a read-only transaction and nothing is poisoned; with
    faults off they answer and a taken tuple is a `UniqueViolation`, which also shows the
    probe forwards); `the_faulted_uniqueness_probe_checks_the_fault` (`testing.rs` unit test:
    `index_probe` on the table's reader, with and without faults). The second exists because
    every `Txn` write reads the row or its key (`get`, `key_owner`) before the uniqueness probe,
    so with faults armed no public call reaches `index_probe`. Both failed creating the index
    with `Unsupported { message: "ordered index \"faulty_v\" on this table's storage" }` (and
    `"t_v"`). Follow-up `c236459`: the unit test's module is `cfg(all(test, not(loom)))`, as
    the crate's other engine-building modules (the loom build had compiled it, 8 filtered
    instead of 7). Lines: production (test-support code under `testing`) +53 −3 against 35;
    tests +56 and +58 against 40.
  - **Item 19** (`867af74`). `debug_assert_no_tie(s, t, ts, chosen)` in `consume` (inside
    `better`, so on the memtable and entries sources' newest entries `≤ T`) and in
    `consume_group` (before its winner test): no source offers `s` at the timestamp an earlier
    source won with. Docs: `ColumnScanInput` and the 29b spec's cut C2 say the order is free and
    why (this also answers the 29b suggestion that reversing the memtable order passes
    `scan_equals_merge_all`: the order is not a requirement). Tests: `scan_equals_merge_all`
    passes in the default, `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column` runs (one test each,
    about 24 s); `two_sources_offering_one_entry_are_an_engine_bug` (`colscan_tests.rs`, debug
    only: `ColumnScanInput::new` given the active memtable twice) failed without the assertion
    with `panic did not contain expected string`, `panic message: "the scan chose a source on a
    tie and returned 3 rows"`; besides, `column_scan` and `column_tables` 17 of 17. Lines:
    production +10 code (+24 −1 with docs) against 2; test +35 against 20.
  - **After the last code commits (`867af74`, `c236459`):** `RUSTDOCFLAGS="-D warnings" cargo
    doc --workspace --no-deps` clean (at `867af74`); loom 43 of 43 (at `c236459`, 7 filtered). Not run: the rest of the full checks
    (whole-workspace default profile, doctests, release clippy, tiny and column runs of the
    whole workspace, bench build, each crate alone, the 200-run load rule, a crash campaign),
    `check-scripts.sh` (no script changed); shellcheck not run.

- **2026-11-27, review fixes of batches A and B, and item 25 (implementer).** Local checks
  only. Before each commit: `fmt`, both clippy lines, `check-disallowed.sh`, `nextest
  --profile ci` (1 310 to 1 317 tests, all passed except
  `eshop_paced_analytics_skips_above_its_capacity` in two runs, which passed alone each
  time). Pre-fix failures were taken on the working tree with the test in place and the fix
  absent; a test-gap row's mutant was applied by hand, its failure recorded, and removed.
  - **Batch A, finding 1 and 8** (`86e5e70`). `create_dir_durable` syncs the parent of `path`
    also when `path` exists, and returns `Io` itself: `create_dir` on `path`, or `sync_dir` on
    the parent whose sync failed. Test `a_retry_after_a_failed_parent_sync_syncs_the_parent_again`
    failed with `left: []`, `right: ["/tmp/rizzdb-dir-retry-…/a"]`. Not covered: an ancestor
    the failed first attempt created above the parent (`a` in `root/a/db` if the sync of
    `root/a` failed) is not synced again by the retry; syncing every ancestor would open
    directories that may not be readable (`0711` homes).
  - **Batch A, finding 3** (`56bf01a`). The manifest's name joins `created` only after its
    `create` succeeded (a failed `create` is removed best effort: at most an empty file, torn
    for `open`), so `remove_created` requires the barrier only when a manifest may hold a
    snapshot. An `append` that failed after `create` still requires it (it may have written
    every byte). Tests: `a_backup_whose_manifest_was_never_created_removes_its_files` failed
    with `sync true, exists false: left ["…04.run", …, "…11.run"]` (seven files; the `exists`
    case alone the same); `a_manifest_removal_that_took_effect_counts_as_removed` (a `remove`
    that takes effect, then fails). Mutants: no `exists` fallback fails the second (`left
    [seven files]`); return on any barrier error fails the first. The reviewer's chaos test,
    run once and not committed: no problem over 26 operations × 2 × 10 cleanup modes × 12
    crashes; data files without a manifest remain only after a failed manifest `append` with a
    failing cleanup sync (18 cases), which the invariant needs. ADR-0040 gains a dated entry.
  - **Batch A, findings 4 and 7** (`9a7a1d4`). The reviewer's
    `finish_refuses_a_torn_tail_covered_only_by_the_loaded_manifest`; with `covered`'s
    `is_durable()` dropped it fails with `Ok(())`. The doc comment of
    `stop_before_cannot_drop_a_record_a_component_holds` moved back to its test.
  - **Batch A, finding 5** (`5f6b380`). The test never reached the select path: deleting
    row 7 with its old put kept leaves a gap (`n = 19`, `R = 20`). It deletes row 0 now, so the
    puts after the tombstone are the whole put range, and asserts one select-path slice per
    scan through `rizzdb_lsm::colscan::select_slices()` (a thread-local counter under `testing`
    only). With the branch disabled: `left: 0`, `right: 1`.
  - **Batch A, finding 9** (`a8f3bd1`). Header lines and index notes; the batch list names
    item 1.
  - **Item 25** (`241666d`, `3bba67d`). The engine's names of those shapes, from the code and
    the specs: no current writer uses a `.tmp` name (item 2's list; Phase 13a writes id-named
    files in place); the only `.tmp` name an engine ever wrote is the Phase 1 (P0)
    checkpointer's `checkpoint-<ts:020>.ckpt.tmp` (Phase 1 spec, checkpointer step 1), which a
    directory bootstrapped by such a binary may still hold beside its P0 checkpoints. The only
    spare name is `SpareMaker`'s `wal-spare-<n:020>.spare`. `remove_leftovers` removes
    `parse_checkpoint_name` names and `is_p0_temporary` names; `WalWriter::create_with`
    removes `is_spare_name` names, the shape `create`'s allow-list already used (moved to
    `wal.rs`). Test `open_removes_only_the_engine_s_own_leftovers` (`rizzdb-log`
    `tests/recovery_v2.rs`: both engine names removed; `notes.tmp`, `wal-spare-mine.txt`,
    `checkpoint-3.ckpt.tmp`, `<1>.sys.tmp`, `wal-spare-7.spare`, `wal-spare-<n:020>.spare.tmp`
    survive byte for byte) failed with `notes.tmp survives`, `left: None`; with only the
    `.tmp` half fixed, `wal-spare-mine.txt survives`. `recovery_cleanup_removes_temporary_files`
    expected `x.tmp` removed and now expects it kept; the recovered-checkpointer unit test
    plants a P0 temporary name. `create` still refuses `checkpoint-<ts>.ckpt.tmp` (it is not
    on its list: no `create` writes it), so `create` and `open` agree on spares and differ on
    that one name. `3bba67d`: `SPARE_PREFIX`'s doc linked the private function (`cargo doc -D
    warnings`). Lines: production +25 −14 with docs (about 10 code lines) against 15; tests
    +53 −2 against 30.
  - **Batch B, findings 1 and 8** (`9647219`). `Display for Decimal` is total: above 18 the
    integer part is 0 (every `i64` is below `10^19`), the units zero-padded to the scale;
    smaller than refusing in `from_physical`, which has no error path and would add a check to
    every read. Test `a_decimal_of_a_scale_above_18_displays` failed with `index out of
    bounds: the len is 19 but the index is 19` in `cargo test -p rizzdb-core --lib` and with
    `--release`; in release it also reads the value back through `from_physical`.
    `avg_finish(10, 2) == 5e-19` for scale 19 is exact in debug and release (`10^19`, its
    double and the one division are exact or correctly rounded); dropping the `10^s` factor
    fails with `left: 5.0`.
  - **Batch B, finding 2** (`f4ef605`). Test `bitmap_only_constructors_refuse_an_ordered_definition`
    (debug only) failed without the asserts with ``called `Result::unwrap_err()` on an `Ok`
    value: ()``. `IndexWriter::new` takes an `IndexShared`, so the test reaches it only through
    the two constructors.
  - **Batch B, findings 4 and 5** (`f401813`). The check is in `run`; `execute_traced` and its
    fallback call `run_counted` without it. `Reader::table_def` returns an owned `TableDef`
    (public trait), so `run` keeps its one clone. Message: "changed shape since the snapshot
    or the plan".
  - **Batch B, findings 6 and 7** (`31c1256`, trailer item 20 for both). Mutants: comparing
    `.columns` only fails `a_retained_plan_of_every_scan_kind_is_refused_after_a_drop_column`
    (`point: Ok([[Int64(1)]])`); folding every column's conjuncts fails
    `a_two_sided_range_pushes_down_both_bounds` (lower `Excluded(Float64(1.0))` on `id`).
    `two_sided_ranges_match_the_model_on_every_path` also runs `id` (8 points) and
    `lines.price` (7 points), about 5 s.
  - **Batch B, observation on `5d0480a`** (`b076b94`); swapping `insert_as`'s checks fails
    with `left: Err(UniqueViolation { .. })`. **Finding 9** (`b0c1707`), comment only.
  - **After the last code commit (`3bba67d`):** `cargo nextest run --workspace` 1 372 of
    1 373 (the failure `eshop_paced_analytics_skips_above_its_capacity`, load-sensitive, item
    23, passed alone); doctests; release clippy; both `cargo doc -D warnings` lines;
    `check-bench-plain.sh`; the four crates alone; loom 43 of 43. Not run: the tiny and column
    runs of the whole workspace, the 200-run load rule, a crash campaign; `check-scripts.sh`
    (no script changed); shellcheck not run.

- **2026-11-27, batch D: items 14, 21–24 and the batch A finding 1 follow-up (implementer).**
  Local checks only. Before each commit: `fmt`, both clippy lines, `check-disallowed.sh`,
  `nextest --profile ci` (1 317 to 1 318 tests, all passed except
  `eshop_paced_analytics_skips_above_its_capacity` once, in the run before item 22, which
  passed alone). **The load rule:** no `stress-ng` on the host, so the equivalent loop is
  `2 × nproc` (8 on 4 vCPUs) shell busy loops `while :; do :; done`, killed after each pass,
  with the other agent's builds beside them (load average 10–15 throughout); the test runs
  alone from its built binary (`--test-threads=1`, `--exact` or the module filter),
  `RIZZDB_SEED` unset, 200 times. "Before" is the parent's test in debug; "after" the new test
  in debug and release.
  - **Batch A finding 1, second half** (`9dbc373`, trailer item 3). `create_dir_durable`
    removes the directories it created (`fs::remove_dir`, best effort, deepest first) before
    returning a failed parent sync. `a_retry_after_a_failed_parent_sync_syncs_the_parent_again`
    now creates two levels (`root/a/db`), fails the sync, and expects the retry to sync `a`
    and `root`; then a retry of the existing directory syncs `a` only. It failed with `the
    failed attempt removes the directories it created`, and with that assertion disabled with
    `left: ["…/a"]`, `right: ["…/a", "…"]` (the retry synced the parent of `db` only). The
    first test also checks that its failed `d` is removed. Lines: production +13 −4 code (+2
    doc lines) against none estimated; tests +17 −4.
  - **Item 21** (`d346d09`). The test waits on `lsm_stats().help_failures == n` instead of
    `vfs.failed() == n` before each advance, and checks `vfs.failed() == 3` at the end. Where
    the window is: `failed()` counts in the `Vfs`, `flush_failed` then sets `retry_at` from
    the clock, `help` returns, `help_failures` counts; the first two advances come 100 ms after
    the `Vfs` count (the `quiet` sleep), so the narrow one was the third (`help_failures` read
    at once: 29a's "2, expected 3") and the final `advance(40)` (an advance before `retry_at`
    moves the backoff's base, and the commit would wait for a clock that no longer moves).
    Load: before 200 of 200 (and 400 of 400 with four copies in parallel beside 4 busy
    loops): the window is microseconds wide and did not show; after 200 of 200 debug, 200 of
    200 release. The race shown instead with a probe: a 20 ms sleep in `flush_failed` before
    `retry_at` (temporary) failed the old test 3 of 3 with `left: 2`, `right: 3` and passed
    the new one 20 of 20. Mutant: the committer ignores the help backoff
    (`help_not_before.is_none_or(..) || true`) fails old and new with `no retry before the
    first backoff (10 ms)`, `left: 10`. Lines: test +9 −4 against 4.
  - **Item 22** (`c1413dd`). After item 17 the test still failed under load: before 190 of
    200 debug, every failure `the writer committed during the build` (12 storage runs in the 10:
    reference 7, column 3, lsm 2; e.g. `RIZZDB_SEED=6284009006256710581` on reference, which
    passes unloaded): the main thread built the index and ran its 30 requests before the writer
    thread's first commit. Continued from it: a shared commit count; the build starts once
    the writer committed (`commits_beyond(0)`), and the requests once it committed again after
    `index_on` returned (the attach), each wait a `yield_now` loop that fails if the writer
    stopped. After: 200 of 200 debug, 200 of 200 release (each run the three storages).
    Mutant: `catch_up` skips every queued record (`writer.touches(record) && false`) fails the
    old test (lsm: `q 0 online` counts differ) and the new one 10 of 10 runs (lsm). Lines:
    test +13 against 0.
  - **Item 23** (`07c0fa8`): **stopped, for the coordinator.** `next_slot(slot, elapsed,
    interval) -> (next, skipped)` is the loop's arithmetic unchanged; the unit test
    `the_paced_analytics_slots_skip_instead_of_bursting` pins five cases and sweeps 40 slots
    × 80 end times at 50 µs (next after the end, at most one interval later unless it is
    `slot + 1`, `skipped = next − slot − 1`). The integration test drops the latency assertion
    and keeps the 5 % slot count and `analytics_skipped > 0`. Before: 0 of 200 debug (197 at
    the latency assertion, 3 at the slot count). After: 196 of 200 debug; the four failures
    are the slot count the spec keeps: `96 queries + 44925 skipped against 40077.8` (+12 %),
    `175 + 37785 against 40025.8` (−5.2 %), `153 + 42847 against 40001.8`, `217 + 44268
    against 40016.1`. Probable cause (not instrumented): a recorded query adds its skipped
    slots when it ends, by the `measuring` flag at that moment, so a query that straddles the
    window's start counts the slots before `t0`, and one that straddles its end drops its own;
    under load a query (about 20 ms) is descheduled for hundreds of ms. Counting slots by their
    scheduled time inside the window would change the harness's accounting, which the spec's
    change does not include; release after not run. Mutants: a burst (`next = slot + 1`) fails
    the unit test (`slot 1 starts now`) and the integration test's slot count (the same
    assertion the old test had); `due` without `+ 1` (a passed slot scheduled) fails the unit
    test only. Lines: production +11 −8 (the function and its doc, the loop) against 15; tests
    +45 −8 against 30.
  - **Item 24** (`67d7457`). `WorkloadConfig` gains `rebuild_after_index_reads` and
    `checkpoint_after_commits` (`None` by default), each beside its time-based trigger in the
    control loop; the test sets the time-based ones to `None`, a rebuild after 4 answered
    index reads and a checkpoint every 500 commits, and `covered` also requires 2 rebuilds
    (the old test's 3 s minimum at one per second gave 2 or more). Before: 200 of 200 debug
    (the run extends to `max_duration` until `covered`, which absorbed this host's load). After:
    200 of 200 debug (2 505 s), 200 of 200 release (918 s). Mutant: `catch_up` skips every queued record fails the old and the new test
    (`automatic path Trace { path: Index, … } diverges from the row path`). Lines: production
    +21 against 25; test +8 −2 against 5.
  - **Item 14** (`5eba859`). Profile `differentials` (`.config/nextest.toml`): the
    `rizzdb-txn` lib's `lsm::tests::colscan_tests::*` and the two `*_authority_equals_the_reference`,
    the binaries `column_scan`, `column_tables`, `columnar`, `differential`,
    `index_differential`, `facet_cross_check` (`rizzdb-txn`) and `differential`
    (`rizzdb-query`), and the model differentials of other binaries: `engine`
    `histories_match_the_model`, `stress` `concurrent_transactions_match_the_model`,
    `lsm_campaign` `mixed_databases_match_the_model_and_the_reference_engine`, `query`
    `two_sided_ranges_match_the_model_on_every_path`, `rizzdb-lsm` `tree` `*equal_the_model*`:
    95 tests in release. `AGENTS.md`'s full checks and a hand-started CI job
    `differentials` run `cargo nextest run --workspace --release --profile differentials`
    (CI cannot start jobs: checked by reading, the workflow parsed with PyYAML; no script
    changed, so no `check-scripts.sh`). Runs: 95 of 95 in 457 s (one test,
    `engine_recovers_after_crash_to_a_model_state`, 421 s with little CPU: the whole run used
    2 min 36 s user; the same test takes 4.1 s in debug, and 95 of 95 took 46 s in the
    second run, so one of its 300 random seeds probably waits on real time in release;
    reported, not chased), then 95 of 95 in 46 s (3 min 9 s with the rebuild). Evidence that
    it can fail: a scan mutation present only in release (`try_skip` skips a boundary group
    whatever the filter: `cfg!(debug_assertions) && !self.excludes(meta)`) fails 33 of 95
    there (colscan unit tests, `column_scan`, `column_tables`, the query differential,
    `column_authority_equals_the_reference`, `scan_equals_merge_all`); the same tree passes
    the colscan, `column_scan` and `column_tables` tests in debug (51 of 51). Lines: config
    +26, workflow +20, `AGENTS.md` +1, against 30.
  - **After the last code commit:** `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`
    clean (at `67d7457`); the release differentials 95 of 95 (at `5eba859`, above). Not run:
    the rest of the full checks (whole-workspace default profile, doctests, release clippy,
    loom, tiny and column runs, `--all-features` docs, bench build, each crate alone), the 3
    full workspace runs of the load rule, "before" counts in release, item 23's release
    "after", a crash campaign; `check-scripts.sh` (no script changed); shellcheck not run.
- **2026-11-27, batch C review fixes and item 26 (implementer).** Local checks only. Before
  each commit: `fmt`, both clippy lines, `check-disallowed.sh`, `nextest --profile ci` (1 322
  to 1 329 tests, all passed each time; no `eshop_paced_analytics_skips_above_its_capacity`
  failure seen). Loom (3 + 40 = 43 tests) passed after C1, C5, item 26 and C8. Pre-fix
  failures were taken on the working tree with the test in place and the fix absent;
  mutants were applied by hand, run, and removed (the reviewer's patch files reused).
  - **C1, C2: item 9's amended budget** (`0579f63`). The entries a commit records are known
    before the prune: `validate_and_assign` now takes the commit's `WriteIndexes` (in place
    of its `taken` list) and computes `ConflictTable::entries_of(writes, taken + freed)`, a
    row and a key per write and one per tuple, exactly what `record` pushes (a unit test
    checks `owed` against it); the budget is `prune_budget(batch, recorded) = max(batch, 2 ×
    recorded)`. Nothing in the commit section moved; prune stays before liveness. `owed`
    stays as the table's count. `config.rs`'s two docs name the formula. Tests:
    `a_single_row_commit_after_a_backlog_prunes_at_most_the_batch` (40 000 prunable
    entries) failed with `left: 40000 right: 1024`; `a_prunable_backlog_drains_over_
    following_commits` failed with `commit 0 pruned 40000` (now 40 commits of 1 024); both
    bulk-load tests, the 62ca9c6 unique one included, pass unchanged. Beyond the work list,
    `bulk_load_with_three_unique_indexes_keeps_conflict_table_bounded`: with one unique
    index a budget that leaves the tuples out still passes (2 × 2 per write covers 3 per
    write), with three it fails (`commit 1: 1500 rows, 4500 keys`). C2: a testing counter of
    prunes stopped at their budget with prunable entries left
    (`Engine::conflict_prunes_stopped`); the two-table small-prunes test asserts it is
    above 0 (367). The `usize::MAX` budget mutant fails three tests (`left: 40000 right:
    1024`, `commit 0 pruned 40000`, `prunes stopped by their budget: 0`). **Measurement**
    (release, the reviewer's `prune_probe.rs`, not committed; 100 commits of 10 000 rows,
    then a GC): the one-row commit took 470.9 µs and 482.5 µs in two runs (review: 539 ms
    with `max(batch, owed)`, 0.52 ms before item 9); the table went from 1 000 001 to
    999 490 rows and keys (1 024 entries pruned). The probe's other figure, a one-row commit
    before the GC (nothing prunable), took 285 ms and 238 ms: not the prune; not chased.
    Lines: production +85 −23 (with docs and the counter) against 10; tests +140.
  - **C3, C4: item 15** (`d360a0f`). The recheck calls `self.pin.check_live()?` before its
    panic. The reviewer's global hook became a per-engine `testing` probe,
    `EngineInner::set_index_read_probe`, in the `set_checkpoint_step_probe` style (taken
    and run once between the entry read and the row fetch). Test:
    `an_ordered_read_under_an_excluded_pin_is_too_old` expects `SnapshotTooOld` for the
    reader's `read_ts`; before the fix it panicked `engine bug: an entry of ordered index
    IndexId(0) names row RowId(0), whose row at 5 has another entry`. The recheck test now
    reads an untouched row first and the stale entry second, `expected = "names row"`; the
    first-row-only mutant fails it (`panic did not contain expected string`, the read
    returned both rows). Lines: production +41 −3 against the item's 25; tests +67.
  - **C5: item 11** (`c304501`). After taking `checkpoint_run` the step returns idle unless a
    checkpoint was requested or `checkpoint_due()` still holds. Test (the residual probe):
    `an_explicit_checkpoint_before_the_task_takes_the_mutex_makes_it_undue` failed with
    `left: (1, 0) right: (0, 0)`. **Deviation:** the step without `checkpoint_run` passes
    that test (the second due check sees the explicit checkpoint either way), so
    `checkpoint_holding_run` asserts in debug builds that the mutex is held (`try_lock`
    gives `WouldBlock`); under that mutant five `lsm_storage` tests fail on the assertion
    (`the_checkpoint_task_follows_wal_volume`, `a_failing_checkpoint_task_backs_off`, …).
    Item 11's test `a_checkpoint_before_a_failed_task_run_keeps_its_wal_mark` changed its
    expectation: in that window the task now runs nothing, so `(0, 1)` "the task's run
    failed" became `(0, 0)` with no injected failure reached; its after-backoff check is
    kept. A failed task run that would undo an explicit checkpoint cannot be set up any
    more, and after item 26 the step no longer touches the mark. Lines: production +14 −1;
    tests +46 −7.
  - **Item 26** (`5f9a417`). The restore moved from the step into
    `checkpoint_holding_run`, which every checkpoint (explicit, task, a stalled helper's)
    runs under `checkpoint_run`: the mark is loaded first and stored back on any error. The
    smaller of the two choices: storing the mark only after an install would move the store
    out of the capture's commit section, where it reads `wal_appended`. Test:
    `a_failed_explicit_checkpoint_leaves_the_task_due` failed with `left: (0, 0) right:
    (1, 0)`. Without the restore it and `a_failing_checkpoint_task_backs_off` fail. A failed
    help checkpoint now also leaves the volume rule due. Lines: production +22 −9 against 5;
    tests +31 against 30.
  - **C7: item 10** (`f474b81`). `make_skips_its_backoff_calls_through_take_skip` (one
    failure, one skipped call, a second failure, three skipped, then the spare). **Deviation:**
    the old load-then-decrement code differs from `take_skip` only under a race no
    single-threaded test can produce, so `take_skip` counts its takes in a `#[cfg(test)]`
    thread-local and the test asserts each skip went through it. The old code in `make`
    fails with `the skip taken by take_skip` 0 ≠ 1; a `make` that never skips fails when the
    skipped call creates a spare (`Io sync … injected`). Tests +51 −2 (8 of them the seam).
  - **C8: item 17** (`3f81530`). `backing_off` is `pub(crate)`;
    `backing_off_holds_only_while_a_registered_index_waits` walks one index through
    `retry_at` in the past, ahead, 1 ns before and at it, the three other lifecycles with
    `retry_at` ahead, and an unknown index. Mutants: no lifecycle check fails `Failed: not
    registered`; `<=` fails `at retry_at`; always true fails `retry_at in the past`. Item
    17's test waits 600 s on the clock seam (was 86 400 s); 200 of 200 under load (8 busy
    loops on 4 cores) in debug and in release. Tests +52.
  - **C9: item 18** (`c718bc5`). `an_ordered_index_is_built_and_dropped_through_the_faulted_
    table`: an online unique build (every earlier row answered), a writer probed before the
    flag (`SchemaChanged`), a drop (`index_trees` 0). Each pair mutant fails it
    (`index_dropped`: one tree left; the backfill pair: rows missing; the completion pair:
    the writer commits), and so does each method alone except `index_backfilled`, which the
    LSM table does not need here (it sets `Backfilled` itself at install; the method runs
    at open for a `Ready` index and on the test-only empty create). Tests +63.
  - **C10: item 19** (`6a16fd4`). `two_runs_offering_one_entry_are_an_engine_bug`: a flushed
    level-0 run offered beside the level-1 run its compaction wrote (`Levels::new` refuses
    one run twice, and a lone run's compaction is a move, so a second level-0 run updates
    the middle sequence and rows 0 and 2 keep one entry offered by both). Without the
    assertion in `consume_group` the scan returns 3 rows. Tests +53.
  - **Not run:** the rest of the full checks (whole-workspace default profile, doctests,
    release clippy, the tiny and column workspace runs, the bench build, each crate alone,
    the release differentials), a crash campaign; `check-scripts.sh` (no script changed).
    Run besides the per-commit checks: `cargo doc` with and without `--all-features`
    (`-D warnings`) and the changed tests under `RIZZDB_LSM_TINY=1` and
    `RIZZDB_STORAGE=column` (16 tests each, all passed). shellcheck not run.

- **2026-11-28, batch D review fixes (implementer).** Local checks only. Before each commit:
  `fmt`, both clippy lines, `check-disallowed.sh`, `nextest --profile ci` (1 332 to 1 334
  tests, all passed each time except one run before `b5d40e7`, below). Pre-fix failures were
  taken on the working tree with the test in place and the fix absent; mutants and the
  reviewer's holds were applied by hand (env-gated), run, and removed. Load runs: the built
  test binary alone, `RIZZDB_SEED` unset, 8 shell busy loops (`while :; do :; done`) on 4
  cores, killed afterwards.
  - **D1–D3: item 3** (`8610575`). `create_dir_durable` normalizes the path (`components()`:
    `.` and a trailing slash go), probes, then creates level by level with `create_dir`; a
    level whose `create_dir` returns `AlreadyExists` is someone else's; on a creation or a
    sync error the levels this call made are removed (`remove_dir`, deepest first, best
    effort). A private seam (`create_dir_durable_probed`, a closure between probe and
    creation) makes the concurrent creator deterministic. Pre-fix (seam only):
    `a_failed_sync_removes_only_the_levels_this_call_created` failed with "the other
    creator's directory is removed"; `a_failed_creation_removes_the_levels_it_created` (a
    300-byte component fails the second `create_dir`) with "the level this call made is
    removed"; `a_path_with_dot_components_is_created_and_cleaned_up` with "the failed attempt
    left `a`". `StdVfs::new`'s doc states the row-111 residual. The reviewer's probes on the
    fix: the `.`, `..`/trailing-slash and symlink probes pass; the foreign-file probe fails as
    row 111 accepts (the retry syncs `a` only; the new test pins that); the 2 000-round race
    probe still loses 456 of 2 000 (1 744 before): rounds where B found A's directory
    already made (B's `create_dir` never returned `Ok`), which the rule "remove what this call
    made" still removes. Reported to the coordinator.
  - **D9, D4: item 23** (`cca37b1`). `next_slot` saturates; pre-fix the new case
    `next_slot(u32::MAX, 30 ms, 100 ms)` panicked "attempt to add with overflow". The slot's
    start is `slot_start`, which the thread sleeps until and records latency from;
    `a_paced_query_s_latency_counts_from_its_slot_s_start` fails under the reviewer's mutant
    13 (`slot_start` returns `first`: 0 against 700 ms). The two doc comments no longer say
    the unit test shows latency equal to the service time.
  - **D5: item 23** (`a4a5a2d`). The window's start and end are set (`OnceLock`) as
    `measuring` goes true and false; after each paced query the skipped slots are counted by
    `slots_in_window` (slot `k` at `k × interval`, window `[t0, end)` as offsets from the
    first slot; an unset bound is `Duration::MAX`), also for the last query before the loop
    stops; queries are still counted by the flag at their end. `window` is `end − t0` (was
    `t0.elapsed()` just after the store; the same within nanoseconds). Pre-fix, with the
    reviewer's holds: hold 15 (a query held across the start) "856 queries + 43162 skipped
    against 40003.27774" (+10 %), hold 16 (across the end) "735 queries + 35250 skipped
    against 40004.02646" (−10 %); after, both pass 3 of 3. Unit test
    `a_skipped_slot_counts_by_its_scheduled_start` (edges, an unstarted and unended window,
    a 1 ns interval, a direct count on synthetic offsets). No report field, golden or
    rendered text changed (no golden holds the count). **Load rule:**
    `eshop_paced_analytics_skips_above_its_capacity` 200 of 200 in debug (648 s) and 200 of
    200 in release (529 s), at `a4a5a2d`.
  - **D6, D8: item 22** (`b5d40e7`). The test resets `SyncStats`' maxima before each build
    and rebuilds (`rebuild_index`, after the writer committed again) until
    `max_attach_records` or `max_forced_attach_records` shows a non-empty attach tail; it then
    waits for a commit that began after the attach (`commits_beyond(c + 1)`), checks the new
    index's unfiltered counts, then the 30 random requests; `commits_beyond` has a 120 s
    deadline; the dead `writer.join() > 0` is dropped. No engine change: the existing maxima
    and `reset_maxima` were enough. **Deviations:** (a) with only the tail condition the
    mutants failed 7–10 of 10 (a tail record that patches `a`–`c` or `e` leaves `d`'s index
    unchanged), so each writer commit also inserts a key no write deletes; then mutant 4
    (`catch_up` skips `apply_private`) and mutant 5 (tail not applied) each fail 10 of 10 per
    storage (reference, LSM, column), with "d's counts after N builds". (b) Under load a
    starved writer lets a build attach between two of its commits: with a bound of 50 builds
    the `ci` run failed once ("no attach tail applied a record in 50 builds", reproduced 2 of
    2 under load, reference storage); measured under load, up to 104 builds were needed. The
    bound is 1 000 builds (a count of events, not a timeout), and the test waits for a writer
    commit before each rebuild. **Load rule:** `filtered_counts_over_an_index_built_online`
    (3 storages per run) 200 of 200 in debug (1 316 s) and 200 of 200 in release (1 170 s).
  - **D7: item 14** (`1609352`). The `differentials` profile adds `rizzdb-txn::conflicts` (7
    tests), `lsm::tests::a_long_history_compacts_and_stays_equal`, the `facets` and
    `facet_positions` `*_equal_a_*oracle::column` tests, `ordered_indexes`
    `index_reads_equal_a_filtered_scan::column`, `schema_evolution`
    `lsm_and_column_tables_evolve_like_the_reference`, the `::column` tests of `facet_paths`,
    `facet_bands` and `bitmap_planner`, `chunk_reads` `fetch_equals_the_scan_oracle`, the
    `column_gather_equals_per_key` binary and `rizzdb-bench::correctness`.
    `rizzdb-query::ordered_planner` has no column variant (its oracle runs on LSM and the
    reference) and is not added. `cargo nextest run --workspace --release --profile
    differentials`: 114 of 114 in 49 s (95 before).
  - **D10: item 24** (`3e95f6d`). `rebuild_after_index_reads`' doc says it fires only with
    `cross_check`; `commits >= 100` left `covered` (a checkpoint follows 500 commits and one is
    required).
  - **Not run:** the rest of the full checks (whole-workspace default profile, doctests,
    release clippy, loom, the tiny and column workspace runs, the bench build, each crate
    alone), the 3 full workspace runs of the load rule, a crash campaign; `check-scripts.sh`
    (no script changed). Run besides the per-commit checks: `cargo doc` with and without
    `--all-features` (`-D warnings`) and the changed tests under `RIZZDB_LSM_TINY=1` and
    `RIZZDB_STORAGE=column` (14 tests each, all passed). shellcheck not run.
- **2026-11-29, item 12 (implementer).** Local checks only. Before each commit: `fmt`, both
  clippy lines, `check-disallowed.sh`, `cargo doc --workspace --no-deps` (`-D warnings`),
  `nextest --profile ci` (1 368 of 1 368 before `1ace3f6`, 1 370 of 1 370 before `59db263`;
  57 skipped each time) and `cargo check -p rizzdb-index --all-targets`.
  - **Item 12** (`1ace3f6`, `59db263`). `1ace3f6` adds `SyncStats::max_attach_mutations`
    (the mutations of an attach of at most N records; reset by `reset_maxima`), with no
    change in behaviour, so the test compiles on the fix's parent. Tests (`sync_tests.rs`,
    `handover` module, `work_batch: 3`): `one_large_commit_is_caught_up_outside_the_section`
    (the `before_attach` hook commits one record of 13 mutations before the first attempt)
    failed on `1ace3f6` with `attached under the section with 13 mutations`;
    `a_large_commit_before_the_last_attempt_restarts_the_handover` (such a record before every
    attempt) failed there with `nothing attached` (`left: 13`, `right: 0`). Fix (`59db263`): `try_attach` checks the cap of `4 × N` queued mutations
    on every attempt, not only with more than N records queued; above it a non-final attempt
    (`max` = `bound`) returns `Retry` and the handover catches up outside the section, the last
    one returns `Overflow` (the existing restart after `rebuild_backoff`). After the fix the
    first test attaches on the second attempt with nothing queued (one retry, no forced
    attach, no overflow, exact), the second retries twice and overflows. Besides the
    per-commit checks: the two tests 50 of 50 in a loop; the `rizzdb-txn` lib tests under
    `RIZZDB_LSM_TINY=1` and under `RIZZDB_STORAGE=column` (186 of 186 each); the loom command
    (43 of 43, warning-free; `loom_handover_attach_misses_no_commit` calls `try_attach`). ADRs unchanged: ADR-0019 states the attach bound as "at most N
    records" and the forced attach's 4 N mutations, and neither statement changes. The new
    counter is not added to the bench's `SyncLine` (which prints `max_attach_records`): that
    would change a report format, which the item does not name. Lines: production about 5
    code lines in `try_attach` plus the counter (+14 −11 and +4, docs included) against 15;
    test +62 against 40.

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
| 1 | minor | No test in `rizzdb-lsm` or `rizzdb-txn` fails when `select_i64` keeps the fused check alive across a gap (`begin` → `alive`); only a `rizzdb-bench` harness test does | Item 1: the reviewer's test, and a colscan case |
| 2 | nit | The select path is described as "a bulk slice"; the condition is `n == r.len()`, which local slices meet too. A slice after a tombstone on that path runs in no fast-tier test | Item 1: the docs; a colscan case |
| 3 | nit | Three `proptest!` blocks in `encoding/tests.rs` ignore `RIZZDB_SEED` | Item 1 |
| 4 | nit | Five doc comments list the folders of the fused check without `select_i64` | Item 1 |
| 5 | nit | Two guards in `select_i64` imply each other; appending to a non-empty `kept` is untested (mutant M21 survives) | Item 1: one guard; the append contract tested |
| 6 | nit | The property test uses encoder-made chunks only; no test plants G7 or G12 at a dropped value; `decode_range`'s fast path has no G12 test of its own in `rizzdb-lsm` | Item 1: the reviewer's planted-violation and structural tests |

### Batch A review (items 1–5), `ultra`, at fc3a26a

Independent reviewer, own copy, no access to the notes above. Verdict: no blocking finding;
every fix's test fails on a revert. 26 reverts and mutants, 5 survive (one equivalent).

| # | Sev | Commit | Finding | Resolution |
| --- | --- | --- | --- | --- |
| 1 | Major | 03d7648 | `create_dir_durable`: a failed or interrupted first attempt leaves the directory; the retry finds it existing and syncs nothing, so the entry may never be durable | Fix: `StdVfs::new` always syncs the parent of `dir`; failing test first (reviewer's `review_retry_after_a_failed_sync_syncs_nothing` shape). Fixed in `86e5e70`; the ancestors a failed attempt created are removed so the retry syncs them, in `9dbc373` |
| 2 | Minor | c268f22 | The create allow-list trusts names: a foreign file under an exact engine name in a data-less directory is removed | Not a defect: an exact engine name in a database directory is the engine's (spec item 2 wording). Decision row 109 |
| 3 | Minor | b145cf2 | `remove_created`: manifest `create` failed, then `sync_dir` (or `exists`) fails → early return leaves seven data files without a manifest and without a crash; two mutants survive | Fix: the synced barrier is required only when a manifest may exist (its `remove` was needed); tests for both paths. Fixed in `56bf01a` (the manifest joins `created` only after its `create` succeeded) |
| 4 | Minor | fc3a26a | Test gap: dropping `is_durable()` from the `finish` check survives | Add the reviewer's test. Added in `9a7a1d4` |
| 5 | Minor | ce5bc28 | `a_slice_after_a_tombstone_takes_the_select_path` passes with the select branch disabled | Fix the test so that it fails on that mutant (a test-visible count of select-path slices). Fixed in `5f6b380` (the test never reached the path) |
| 6 | Minor | c268f22 | `StdVfs::list` shows regular files only: a sub-directory or symlink does not refuse `create`; a refused directory gains `LOCK` | Accepted, nothing is deleted; line in suggestions. Decision row 109 |
| 7 | Nit | fc3a26a | Misplaced doc comment in `recovery_v2.rs`; `Engine::open` `# Errors` | Fix. Fixed in `9a7a1d4` |
| 8 | Nit | 03d7648 | Parent-sync error reported as `create_dir` on `dir` | Fix with finding 1 (op name `sync_dir`, the parent's path). Fixed in `86e5e70` |
| 9 | Nit | docs | ADR-0038/ADR-0040 amendments lack the `Amended:` header line and README note; `*.tmp` suggestion line missing; batch list omits item 1 | Fix. Fixed in `a8f3bd1` (the suggestion line was added in `2397c73`) |
| 10 | Pre-existing | — | `open` removes every `*.tmp` and every `wal-spare-*` name; `create` and `open` disagree on a leftover | New item 25 in this phase (decision row 109). Fixed in `241666d`, `3bba67d` |

### Batch B review (items 6, 7, 8, 13, 16, 20), `high`, at 03d9a29

Independent reviewer, own copy. Verdict: accept, no blocking or major finding; no wrong result;
the folded pushdown is always a superset (19 008 typed two-sided ranges match the model).
5 reverts all fail the commits' tests; 21 mutants, 5 survive (one equivalent).

| # | Sev | Commit | Finding | Resolution |
| --- | --- | --- | --- | --- |
| 1 | Minor | 51e81c4 | `Display for Decimal` indexes `POW10[scale]` for scale > 18 in release (`from_physical` builds it unchecked) | Fix, failing test first (release-visible: read the value back). Fixed in `9647219` |
| 2 | Minor | 17cfd08 | `&[]` removed the loud check for internal bitmap code; six bare `[0]` sites in `index/read.rs` | Fix: `debug_assert!(!def.is_ordered())` in the constructors, `.first().expect(BITMAP)` at the sites. Fixed in `f4ef605` |
| 3 | Nit | 17cfd08 | `BitmapCond::column()` panics for a hand-built condition over an ordered index | Accepted: documented `# Panics`, planner-only caller. Decision row 109 |
| 4 | Minor | 853f29f | The definition check clones and deep-compares on every `run` and after every `execute` planned | Fix: check in public `run` only (`execute` plans under the same snapshot). Fixed in `f401813` |
| 5 | Nit | 853f29f | `SchemaChanged` doc/message describe only the writer case | Fix. Fixed in `f401813` |
| 6 | Nit | 853f29f | Comparing `.columns` only survives: no plain DROP COLUMN case; two scan kinds only | Add the reviewer's tests (drop-only; six scan kinds). Added in `31c1256` |
| 7 | Nit | 03d9a29 | Folding all columns survives the new tests; only `Float64` results | Add `id > 2 AND value > 1.0` forced to table columns; integer and decimal columns in the model test. Added in `31c1256` |
| 8 | Nit | 51e81c4 | `avg_finish` invalid path untested for value | Pin `avg_finish(10, 2) == 5e-19` for scale 19. Pinned in `9647219` (exact in debug and release) |
| 9 | Nit | 3df3f45 | `facets.rs:268` comment gives the corrected-away reason | Fix. Fixed in `b0c1707` |
| — | Obs | 5d0480a | `DuplicateKey` before `UniqueViolation` untested for `insert_as` | Add test. Added in `b076b94` |
| — | Obs | 51e81c4 | `rizzdb-lsm` `encoding.rs` `expect` on an invalid Decimal | Accepted: the type comes from a validated definition. Decision row 109 |

### Batch C review (items 9, 10, 11, 15, 17, 18, 19), `ultra`, at 867af74

Independent reviewer, own copy. Verdict: not ready as it stood — two major findings (items 9
and 15), none blocking; items 10, 11, 17, 18, 19 do what the spec says. Item 19's claim held:
no tie through the engine (reading of every root swap; the full default profile under tiny,
column and both; a stress hunt of about 25 000 column scans per storage whose validation
mutant does panic). 8 reverts, 23 mutants; 11 survive (3 equivalent).

| # | Sev | Commit | Finding | Resolution |
| --- | --- | --- | --- | --- |
| 1 | Major | 62ca9c6 | The spec's budget `max(batch, owed)` prunes the whole backlog under the commit mutex: a one-row commit after a 1 000 000-row backlog takes 539 ms in release (0.52 ms before) | Spec amended (decision row 110): the budget is `max(batch, 2 × the entries this commit records)`; failing test first (a one-row commit after a backlog prunes at most the batch): `0579f63` |
| 2 | Minor | 62ca9c6 | `TestHooks::conflict_prune_batch` inert; the small-prunes test no longer stops a prune inside a commit's entries; budget `usize::MAX` survives | Restored by finding 1's fix; a test that kills the `usize::MAX` mutant: `0579f63` |
| 3 | Major (debug) | 2f3f082 | The recheck panics "engine bug" where the contract is `SnapshotTooOld` (pin excluded between the entry read and `multi_get`) | Fix: `self.pin.check_live()?` before the panic; reviewer's repro as the failing test: `d360a0f` |
| 4 | Minor | 2f3f082 | The test reads one row (recheck-first-row-only survives); `expected = "engine bug"` too wide | Two rows, the second one wrong; `expected = "names row"`: `d360a0f` |
| 5 | Minor | dd1b570 | The due check is not repeated under `checkpoint_run` (a spurious task checkpoint after an explicit one, pre-existing); no test pins the mutex (step without `checkpoint_run` survives) | Fix: re-evaluate `checkpoint_due()` under the mutex, failing test first; the mutex pinned by a debug assertion in `checkpoint_holding_run`: `c304501` |
| 6 | Minor, pre-existing | — | A failed explicit `checkpoint()` leaves `checkpoint_wal_mark` advanced: the task runs no checkpoint although the WAL is over the threshold | New item 26 in this phase (decision row 110): restore the mark on error in `checkpoint_holding_run`; failing test first: `5f9a417` |
| 7 | Minor | 5376a22 | The two-thread test detects the old code in about one run of eight; the skip in `make` is tested nowhere (two survivors) | A deterministic test of `make`'s skip that kills both: `f474b81` |
| 8 | Minor | a210ca6 | Nothing pins when `backing_off` is false (three survivors); the test would spin to its deadline on a regression | Tests for false (no registered index; `retry_at` past; boundary); a short deadline: `3f81530` |
| 9 | Minor | 66bb2f5 | Five forwarded `ApplySink` methods unpinned | A fault test that drops and builds an ordered index: `c718bc5` |
| 10 | Nit | 867af74 | The assertion in `consume_group` has no firing test | Add one (a format-2 run offered twice): `6a16fd4` |
| — | Obs | — | `async_and_sync_histories_recover_to_a_prefix` took 486 s once (a 60 s `stall_timeout` after a halted device, seed 10646864465736333409) | Line in suggestions (`0c66d69`) |

### Batch D review (items 14, 21–24 and the item 3 follow-up), `high`, at 67d7457

Independent reviewer, own copy. Verdict: no blocking finding, accept with follow-ups.
`next_slot` equals the old arithmetic on 21.4 million inputs; the release profile passes 95 of
95 in 86 s; 12 production mutants, old against new test.

| # | Sev | Commit | Finding | Resolution |
| --- | --- | --- | --- | --- |
| 1 | Minor | 9dbc373 | The cleanup removes a directory a concurrent creator made (`missing` is what the probe found missing, not what this call created): the other opener returns `Ok` on a deleted directory in 1 744 of 2 000 rounds | Fix: create level by level with `create_dir`, remove only levels whose mkdir returned `Ok`; failing test first. Fixed in `8610575` (a concurrent creator that found the directory made still loses it: notes) |
| 2 | Minor | 9dbc373 | A retry still leaves an ancestor unsynced when the cleanup did not happen (a foreign file appeared, `remove_dir` failed, `create_dir_all` failed midway) | Fix: clean up on the creation error path too; the doc states what a retry guarantees after a failed cleanup (the parent of `dir`). Residual accepted (row 111). Fixed in `8610575` |
| 3 | Nit | pre-existing | `root/a/db/.` on a fresh path fails and leaves `a` unsynced | Fix: normalize the path first. Fixed in `8610575` |
| 4 | Minor | 07c0fa8 | With the latency assertion gone nothing checks that paced latency is measured from the scheduled slot (mutant survives) | Fix: a test that the recorded latency starts at the slot's scheduled time. Fixed in `cca37b1` (`slot_start`) |
| 5 | Minor | 07c0fa8 | Item 23's residual confirmed: a query's skipped slots are all counted on the flag read when the query ends (±10 % when a query straddles a window edge) | Fixed in this phase after all (row 111 withdraws row 110(f)): a skipped slot counts when its scheduled time lies in the window; failing test first; then the 200-run load rule. Fixed in `a4a5a2d`; 200 of 200 in debug and in release |
| 6 | Minor | c1413dd | The facet test does not deterministically prove a build under commits (catch-up and attach-tail mutants survive 3–9 runs of 10; a final assertion that cannot fail) | Fix: assert from engine stats that catch-up or the attach tail applied a record, rebuilding until it did; wait for a commit begun after the attach; repair or drop the dead assertion. Fixed in `b5d40e7` (mutants 4 and 5 fail 10 of 10 per storage; 200 of 200 in debug and in release) |
| 7 | Minor | 5eba859 | `rizzdb-txn::conflicts` (the model differential of the commit's cross-check) is not in the `differentials` profile; a list of column-storage oracle tests outside it | Add `conflicts` and the listed oracle tests. Fixed in `1609352` (114 tests) |
| 8 | Nit | c1413dd | `commits_beyond` has no deadline | Fix. Fixed in `b5d40e7` |
| 9 | Nit | pre-existing | `next_slot(u32::MAX, …)` overflows | Fix: saturating arithmetic and a case. Fixed in `cca37b1` |
| 10 | Nit | 67d7457 | `rebuild_after_index_reads` never fires without `cross_check` (undocumented); `commits >= 100` dead in `covered` | Fix both. Fixed in `3e95f6d` |
