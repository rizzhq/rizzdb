# Phase 29c log

Spec: [phase-29c-index-crate.md](../phase-29c-index-crate.md); ADR
[0041](../../../adr/0041-foundation-crate-and-index-crate.md). Every claim rests on **local
checks only** until GitHub Actions starts jobs again (row 81).

## Implementation notes

- **2026-11-26, inputs.** The user chose a full extraction of `rizzdb-index` (row 87). A second
  read-only design study (code at `503c3b3`, with 29a's later items assumed as specified)
  produced the foundation's contents, the cuts with their pins and the residue. It had not
  read ADR-0008, ADR-0016, ADR-0022, ADR-0029–ADR-0033; the review below did.

### Item 1 (the "before" binary; B1; B2; B3), 2026-11-28

- **The "before" binary (criterion 9).** Built at `79c9479` (the commit before B1), clean
  tree, `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, with `cargo build --release -p rizzdb-bench
  --bin rizzdb-experiment` (no features: no `verify`, so no `testing`; the runs print
  `testing: off`), in the workspace's `target/release`, then copied out of the repository to
  the session scratch directory as `29c-before/rizzdb-experiment-79c9479` (sha256
  `57e24175…f1db563f`). The scratch directory is not durable: at the phase close the binary
  is rebuilt the same way from `79c9479` if it is gone (a `git worktree` is not needed:
  `cargo build` at that commit). Runs: on the session host (4 CPUs, ext4 on `/dev/vda`, load
  average below 1, nothing else running), five rounds, each round one of each in this order
  (interleaved): `commit-disk --dir D --seconds 1 --paced-seconds 1` (D a fresh empty
  directory per run), `latency --seconds 1 --rows 1000` (reference storage),
  `latency --seconds 1 --rows 1000 --storage lsm --representations index`: the smoke scales
  of `scripts/check-bench-plain.sh`. Figures (µs, or ns per mutation), min / median / max of
  the five runs:

  | Figure | min | median | max |
  | --- | --- | --- | --- |
  | commit-disk A W=1 `commit()` p50 | 143.0 | 166.0 | 190.1 |
  | commit-disk A W=1 `commit()` p99 | 287.9 | 367.3 | 436.3 |
  | commit-disk A W=1 section hold mean | 3.9 | 4.1 | 4.9 |
  | commit-disk A W=16 `commit()` p50 | 682.2 | 709.4 | 791.7 |
  | commit-disk A W=16 `commit()` p99 | 1 503.8 | 1 942.7 | 2 087.8 |
  | commit-disk A W=16 section hold mean | 14.3 | 14.7 | 20.8 |
  | commit-disk B (paced) `commit()` p50 | 225.4 | 255.0 | 281.1 |
  | latency reference, single-row `commit()` p50 | 14.3 | 19.9 | 25.8 |
  | latency reference, single-row `commit()` p99 | 47.5 | 63.2 | 89.4 |
  | latency reference, `Commit` hold mean | 7.0 | 9.5 | 10.3 |
  | latency reference, sync apply (ns per mutation) | 3 291.5 | 4 260.1 | 5 401.9 |
  | latency lsm+index, single-row `commit()` p50 | 21.9 | 22.8 | 30.0 |
  | latency lsm+index, single-row `commit()` p99 | 54.0 | 83.1 | 101.9 |
  | latency lsm+index, `Commit` hold mean | 9.1 | 9.5 | 13.1 |
  | latency lsm+index, sync apply (ns per mutation) | 3 918.6 | 4 240.2 | 5 890.4 |

  The commit-disk figures are dominated by `fdatasync` on a virtual disk (the section hold
  is the part the cross-crate calls can move); the after-run at the close uses the same
  commands and the same extraction (A rows' `commit` p50/p99 and `section` mean, B's
  `commit` p50; the latency run's `"single-row commit() call"` p50/p99, the `Commit` lock
  line's `hold_mean` and `apply_ns_per_mutation`).
- **B1, the new tests, written and run before the cut** (in `checked_vfs::tests`, debug,
  `cargo nextest run -p rizzdb-txn --lib`): (i)
  `a_cross_check_inside_a_section_resets_the_rollover_state`: a WAL segment created and
  header-synced in a section (armed), `enter_cross_check` entered and dropped, then
  `sync_dir` in the same section: **flagged** today (debug: the violation panic; the counter
  is 1). Entering and leaving the cross-check each reset the state. (ii)
  `a_panic_after_arming_leaves_no_rollover_state`: a panic after arming, caught; no
  violation counted; the next section's `sync_dir`: **flagged** (the unwind dropped the
  guard, which reset the state). Both passed at `79c9479` plus the tests. Both assert the
  release outcome too (counter 1, no panic); release was not run for them.
- **B1, the cut.** `Rollover`, `ROLLOVER` and `reset_rollover` moved from `checked_vfs.rs`
  to `locks.rs`, beside `SECTION`; `ROLLOVER` is still a `std::thread_local!` in every build,
  `reset_rollover` keeps `cfg(not(loom))` and is now private; `enter` and
  `SectionGuard::drop` keep their statements, order and `cfg`s (only the path of the reset
  call changed); `CheckedVfs` reads and sets the state through `rollover()` and
  `set_rollover(Rollover)`, both unconditional. **Difference from the spec's text:** the two
  functions and `Rollover` are `pub(crate)`, not `pub`. `locks` is a `pub` module of
  `rizzdb-txn`, so `pub` would add three items to the engine's public API now (and a `pub fn`
  over a `pub(crate)` enum trips `private_interfaces` under `-D warnings`); their
  neighbours (`enter_commit_section`, `in_commit_section`) are `pub(crate)` too, and the
  spec makes the section functions `pub` in the foundation at the move ("The foundation
  move"). They become `pub` there with the rest. Pins: the two new tests and the three
  named existing ones (all of `checked_vfs::tests`, 12 passed); the ci profile (1 343
  passed); the loom command (43 tests: 3 in `rizzdb-lsm`, 40 in `rizzdb-txn`, warning-free
  under `-D warnings`).
- **B2, one move commit (`37193cb`).** `WaitHistogram` (`synchronous.rs` → `locks.rs`),
  `publish_to` (`lib.rs` → `stream.rs`), `RootCell` (`root.rs` → a new `cell.rs`), `RepId`
  (`repr.rs` → `root.rs`), `PoisonOnUnwind` (`synchronous.rs` → `lib.rs`). No call site was
  rewritten: the engine's paths are kept by `pub(crate) use crate::cell::RootCell` in
  `root.rs` and `pub(crate) use crate::PoisonOnUnwind` in `synchronous.rs` (six call sites in
  `ddl.rs` and one in `lib.rs` name `synchronous::PoisonOnUnwind`, and `open.rs` and `lib.rs`
  name `root::RootCell` in code, which `check-move.py` cannot rewrite: `synchronous::` and
  `root::` are not `crate::`-rooted), by `repr.rs`'s `pub use crate::root::RepId` (`pub mod
  repr` keeps its public path, as "The foundation move" asks) and by a private
  `use crate::stream::publish_to` at the crate root (`crate::publish_to` of the handover loom
  model resolves through it). `use` lines changed in `storage.rs`, `lib.rs` and
  `synchronous.rs` (whose now test-only `Ordering` import is `#[cfg(test)]`); `locks.rs`
  imports `AtomicU64 as StdAtomicU64` and `stream.rs` imports `crate::stream` so the moved
  text is unchanged. These re-exports are temporary: the move into the new crates retires
  them (the closing commit removes the unused ones). **Visible difference:** `WaitHistogram`
  is now also reachable as `rizzdb_txn::locks::WaitHistogram` (`locks` is a `pub` module);
  `rizzdb_txn::WaitHistogram` is unchanged. `check-move.py 37193cb`: **MOVE** (5 blocks, no
  rustfmt fallback, no rewrite, no allowance needed). `check-mir.sh` on the same tree and
  parent (a `git commit-tree` object, `c580864`, checked before the commit; the commit's
  tree was compared equal to it): **EQUAL**, 14 109 items in 1 crate × 4 configurations,
  144 s, 3.2 GB of target directories under the session scratch (removed). Pins:
  `an_authority_panic_poisons`, `loom_handover_attach_misses_no_commit` (in the loom
  command: 43, warning-free); the ci profile (1 343 passed).
- **B3.** `IndexWriter::apply_mutation(&mut self, ts, m: &RowMutation, row: Option<&Row>)`,
  `apply_position(p, ts, m, row)` and `unchanged(p, m, row)`; a private free function
  `after_image(m, image) = put_row(m).or(image)` in `index/writer.rs`, called where the
  writer built an `Applied` (the live apply in `apply_private`, and `replay_position`, which
  read only `.row` of one): the same expression, so the same row. `index/writer.rs` no longer
  names `Applied`. **Pin edited:** none of the four named pins calls the changed methods;
  `the_global_bit_count_catches_an_extra_bit_in_a_large_index` (`index/tests.rs`, debug
  only) called `apply_mutation(ts, &Applied::insert(&m))` and now calls
  `apply_mutation(ts, &m, put_row(&m))` (the row `Applied::insert` set); `index.rs`'s test
  import follows. Pins: `dirty_on_change_matches_a_model_on_every_storage`,
  `seven_positions_one_scan_one_apply_and_the_patch_rule`,
  `unchanged_puts_leave_the_dirty_set_alone`,
  `two_positions_replay_and_settle_equal_a_fresh_build` and the edited test (5 passed); the ci
  profile (1 343 passed); the loom command (43, warning-free). Not in the spec: `recovery.rs`
  still computes an after-image as `Applied::new(m, image.as_ref(), None).row` for its own use
  (not the writer's); left as it is.
- **Item 1 status.** Commits `9459af1` (B1 tests), `9d8b863` (B1), `37193cb` (B2), `3bb2325`
  (B3), local only (not pushed). Before each code commit: `cargo fmt --check`, both clippy
  runs, `check-disallowed.sh`, the ci profile (1 343 passed, 57 skipped each time), `cargo doc
  -D warnings`, the loom command. Not run for item 1: the full checks of the done gate (the
  full nextest, the differentials in release, the tiny and column configurations, the
  `--all-features` docs), which belong to the batch's done gate; the B1 tests in release.

### Item 2 (B4–B9, B11), 2026-11-28

- **B4.** `RetainedValues` and `RetainedBatch` moved from `authority.rs` to `index/keep.rs`
  (which moves as `keep`), `IndexDelta` to `ordered.rs` (whose `IndexDelta` moves in I4), each
  text unchanged. `authority.rs` keeps `pub use crate::index::{RetainedBatch, RetainedValues}`
  and `pub use crate::ordered::IndexDelta`, so `rizzdb_txn::authority::*` (a `pub` module), the
  storage traits and the three storages are unchanged; `index.rs` gains `pub use
  keep::{RetainedBatch, RetainedValues}` (the crate's `pub(crate) use keep::*` glob cannot be
  re-exported as `pub`). The module doc of `authority.rs` says where they are defined. Pin:
  the build. Not required, run for information on an uncommitted `git commit-tree` object:
  `check-move.py` maps both blocks (`authority.rs:370-397 -> index/keep.rs:11-38`, 2 items;
  `authority.rs:39-50 -> ordered.rs:22-33`, 1 item) with no rustfmt fallback and reports
  "NOT A MOVE" only for the three new re-exports (`--allow-pub`, not in a trailer) and the
  imports they create, which a definition move with a kept path needs. The ci profile: 1 343
  passed, 57 skipped.
- **B5.** `row_keeps_bounded(&dyn Gc, shared, p, horizon, batch, max)` became `keeps_of(retained:
  RetainedBatch, position: &BitmapColumn) -> Keeps` in `index/keep.rs`, the same mapping (bands
  of a banded position, `RowId.sequence` keys); `keep.rs` no longer names `Gc` (except in a
  doc link) or the shared state. `prune_position` builds the `RowId`s and calls
  `authority.gc.retained_values(horizon, position.column, &shared.defaults[p], &ids, max)`
  itself, after the hook and before the section as before, with the same error path
  (`prune_read_errors`, the pass ends), then `keeps_of`. **Edited pins and sites:** the three
  unit tests of `index/tests.rs` that called `row_keeps_bounded`
  (`per_row_prune_matches_p0_dirty_set`, `a_row_changed_after_its_keep_set_is_skipped`,
  `a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code`) call a test helper
  `retained_keeps` that does the same two steps; one doc line of
  `banded_reads_and_prunes_take_the_band` names `keeps_of`. **Not in the spec's list:** the
  loom model's `Model::prune_position` (`index/loom_tests.rs`) also called it and does the two
  steps inline (B8 rewires the model again). Pins: the five named lib tests and all 13 of
  `tests/index.rs` (the hook tests among them); the loom library build (`-D warnings`); the
  ci profile (1 343 passed).
- **B6.** `RowSource`, `RowChunks` and `RowChunk` in a new `index/source.rs` (which moves as
  `source`), the spec's shape with doc comments; `index.rs` has `pub use source::*`. The
  adapter is in `table.rs`: `impl RowSource for dyn TableReader + '_`, `row` = `get`, `rows` =
  `scan(ts, RowIdRange::all(), Projection::Rows, None)` wrapped in `ReaderRows<'a>(Box<dyn
  ChunkedRead + 'a>)`, whose `next_rows(max)` is one `next_chunk(max)` with
  `fetched.into_rows()` and `more` (`examined_through` dropped), `columns` = `multi_get(ts,
  ids, Projection::Columns { def, columns })` with `.into_batch().expect("a projected read")`.
  `settle_loaded`, `settle_position` and `LoadedIndexWriter::settle` are generic over `R:
  RowSource + ?Sized` (callers unchanged: `&*authority` is `&dyn TableReader`); the build's row
  loop in `IndexBuild::build` reads through `RowSource::rows` / `next_rows` (B7 moves the loop
  into the writer). The same reader calls at the same points; `writer.rs` no longer names
  `TableReader`. **Differences from the spec's text:** `ReaderRows` is `pub` (an associated
  type of an impl of a `pub` trait cannot name a `pub(crate)` type, E0446; `table` is a
  private module, so it is not reachable from outside); `rizzdb_core` has its own `RowChunk`
  (imported by `table.rs`), so the adapter names the index's by path; `RowSource::columns`
  has no caller until B13 and carries `#[allow(dead_code)]` with that reason (B13 removes
  it). Pins: `two_positions_replay_and_settle_equal_a_fresh_build`,
  `multi_column_and_banded_index_files_load_at_open`, all 32 tests of `index_file::tests` (the
  settle tests among them), `tests/persisted_recovery.rs` and `tests/read_errors.rs` (26
  passed); the loom library build. The ci profile: the first run failed one test of
  `rizzdb-log`, `sim::tests::a_waiters_hold_excludes_its_wait` (a real-time test: a 200 ms
  hold must show as a wait of at least 150 ms and the append's own hold below 50 ms; the run
  took 172 s against about 105 s before, a loaded host), which this cut cannot reach
  (`rizzdb-log` is below `rizzdb-txn`); it passed five times alone, and the ci profile's rerun
  passed (1 343).
- **B7, the new test, written and run before the cut** (`index/tests.rs`):
  `a_handover_build_equals_a_replay_of_the_whole_log`. On each storage (reference, LSM,
  column), 80 seeded inserts, deletes, patches of either column and full updates over 16 keys,
  then a two-position index (`cat` banded at `[1]`, `w`); `IndexBuild::build` at `visible_ts`
  with `work_batch` 3 (several chunks) must equal, at both positions (`image_at`, rules
  checked on both), a writer that replays the whole WAL from an empty state (`replay_exact`,
  no images) and settles at `visible_ts`; `builds` rises by 1 and `build_rows_read` by the
  number of live rows; `root().rows` is that number. Passed at `5bd1870` plus the test; checked
  to fail with the build loop stopping after its first chunk (a temporary edit, undone).
- **B7, the cut.** `IndexWriter::build_from<R: RowSource + ?Sized>(shared, stats, limit, tb,
  rows: &R, work_batch) -> Result<IndexWriter>` (`index/writer.rs`) holds the row loop: the
  writer created with `shared.def.table`, `rows.rows(tb)`, `next_rows(work_batch)`, `load`
  and `build_rows_read` per row, `builds` at the end (counted through the writer's own
  statistics handle, so no extra `Arc` clone). `IndexBuild::build` keeps the table lookup,
  calls `debug_assert_readable(tb)` and then `build_from(…, &*authority, engine.work_batch())`.
  Differences: the spec's one (the assertion runs before the writer is created, debug only),
  and `engine.work_batch()` is read once before the loop instead of once per chunk (it is
  `config.test_work_batch().max(1)` of an immutable configuration: the same value). Pins:
  `panic_injection_disconnects_and_rebuilds_the_index`,
  `two_positions_replay_and_settle_equal_a_fresh_build`, the new test, `tests/index_differential.rs`
  (4 passed, 146 s), `handover_builds_stream_within_two_chunks` (`rizzdb-bench`'s
  `tests/experiments.rs`, where it lives); the loom library build; the ci profile (1 344
  passed).
- **ADR-0024, late.** ADR-0041's header lists for 0024 "a second, narrower read contract
  `RowSource`", and the spec's rule puts an amendment in the commit of the cut that changes
  what an ADR describes: B6's commit (`5bd1870`) should have carried it and did not. A
  separate docs commit after B7 adds the dated amendment (`RowSource`, its adapter, and a
  pointer to the B4 types, whose change of crate is amended at the move).
- **B8.** `install_step(sync, rep, epoch, shared, position, horizon, rows, keeps, cursor, max,
  locks, sync_stats) -> InstallOutcome` and `enum InstallOutcome { Installed { next, done },
  Skipped, Disconnected }` (`Clone, Copy, Debug, PartialEq, Eq`) in `index/writer/prune.rs`,
  beside `install_prune`. The statements are the ones `prune_position` ran between taking and
  leaving the maintenance section, in their order: `take_retired`; `catch_unwind` over {epoch
  equals the captured one → `get_mut(rep)` → `index_writer()` → `install_prune(…,
  PRUNE_INSTALL_CONTAINERS)` → `publish` if `done.changed`}; on success the retired list back,
  then `record_prune_install` (`Installed`); no writer or another epoch: the list back
  (`Skipped`); a panic: `disconnect` of the writer if present, the list back, `retire(rep)`,
  `disconnects += 1` (`Disconnected`). The pass keeps root load → `select_batch` → the hook →
  `retained_values` → `keeps_of` → the episode on the first install → `maintenance_section` →
  the step → its own counters (`prunes_skipped` while the guard is held on `Skipped`;
  `pruned |=`, `prune_installs[p]`, `rows_cleaned[p]` on `Installed`) → `drop(guard)` →
  `cursor = next` → `between()`; on `Disconnected` it returns (the guard is dropped by the
  return, as before). One reordering inside the section: `record_prune_install` (the step)
  now runs before `pruned |= done.pruned` (the pass), which was its predecessor; `pruned` is
  a local, so nothing observable changes. The step drops no `Retired`, `Keeps`, batch or
  guard (`keeps` and `rows` are borrowed; old roots go back into `sync.retired`), and the
  only statements outside its `catch_unwind` are those that were outside it before.
  **Difference from the spec's signature:** `rows: &[(Timestamp, u64)]`, not `&[u64]`:
  `install_prune` takes the batch's `(dirty timestamp, sequence)` keys (it keeps the cursor
  by key and removes `(since, seq)` from `dirty_by_ts`), as the pass passed them before.
  **`as_any_mut` is gone:** `SyncWriter::index_writer(&mut self) -> Option<&mut IndexWriter>`,
  `#[doc(hidden)]`, default `None`, overridden by `IndexWriter` only (`Some(self)`); `LogWriter`
  keeps the default. Its users: the step, `check_bitmap_index_fresh` (two sites), the
  `with_writer` helpers of `index/tests.rs` and `index_file_tests.rs`, and three test sites
  that took a freshly built writer out of its box (`two_positions_replay_and_settle_equal_a_fresh_build`,
  B7's new test, and one in `index_file_tests.rs`). `grep -rn as_any_mut crates/`: empty. The
  module doc of `synchronous.rs` is rewritten (the framework names the index writer in one
  place, `index_writer`); `SyncReps::get_mut`'s doc follows. ADR-0016 and ADR-0035 gain dated
  amendments in this commit.
  **The loom models.** `Model.section` is a `Mutex<SyncReps>` holding the writer (built by
  `IndexWriter::new` and `load`, attached into the set's retired list, which is dropped);
  `commit` and `commit_row` call `SyncReps::apply` (which applies and raises `applied`
  through `advance`, as the model did by hand) and, after unlocking, drop what
  `take_retired` returned; `prune_position` captures the epoch first, as the pass does, and
  calls `install_step` under the lock (the model's own `&batch[..keeps.examined]` and cursor
  as before), drops the retired list after unlocking, and asserts the outcome is `Installed`
  (a panic inside the step would otherwise be turned into a disconnect and could hide). The
  model keeps `sync_stats` and its own `index_stats` handle (the two-position model reads
  `prune_rows_skipped` from it instead of from the writer). This rewires the four models of
  `index::loom_tests` (`loom_index_root_capture_is_atomic` commits only) and, through
  `Model::prune`, `loom_excluded_index_reader_never_sees_a_pruned_root`. `preemption_bound`
  stays 3 in all four that set it. **Not as the spec says:** `IndexWriter::for_tests` does not
  exist yet (it is B16's testing surface), and `IndexWriter::new` and `load` are ungated
  production items, so there was nothing to gate for loom; `index.rs`'s loom-only import of
  `Retired` went. Hand check that the models run the real step: with `install_prune`'s
  `since > keeps.captured` skip disabled (a temporary edit, undone),
  `loom_per_row_prune_skips_rows_changed_after_capture` fails in `assert_exact_or_dirty`.
  **Loom run time** (release, the session host; the test binary run directly, five runs each,
  ms, before at `044d56c` / after):

  | Model | before | after |
  | --- | --- | --- |
  | `loom_index_root_capture_is_atomic` | 15 16 16 8 8 | 8 8 9 9 10 |
  | `loom_per_row_prune_skips_rows_changed_after_capture` | 5 5 5 5 5 | 5 6 6 5 5 |
  | `loom_per_row_prune_with_a_same_value_commit` | 5 5 5 5 5 | 5 5 5 5 5 |
  | `loom_two_positions_prune_one_while_a_commit_changes_the_other` | 70 71 76 78 71 | 72 75 72 95 80 |
  | `loom_excluded_index_reader_never_sees_a_pruned_root` | 5 5 5 5 5 | 5 5 5 5 5 |
  | the 40 `rizzdb-txn` loom tests, one thread | 3 592 | 3 482 |

  The loom command as in `AGENTS.md` (parallel test threads): 43 passed (3 + 40),
  warning-free, `rizzdb-txn` part 4.39 s before, 7.22 s and 8.05 s in two runs after (its
  slowest tests are not these models; the single-thread totals above agree, so the parallel
  figure is host noise). Pins: `a_panic_in_a_prune_install_disconnects_the_index`,
  `per_row_prune_matches_p0_dirty_set`, `a_row_changed_after_its_keep_set_is_skipped`,
  `a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code`,
  `banded_reads_and_prunes_take_the_band` (5 passed); the five models in the loom command; the
  ci profile (1 344 passed).
- **B9.** `IndexShared::prune_hook` is `std::sync::Mutex<Option<BatchHook>>` (testing-gated),
  with `pub type BatchHook = Box<dyn FnMut(&[u64]) + Send>` in `index/shared.rs`, which no
  longer imports `EngineInner`. **Difference from the spec's text:** the alias `BatchHook`
  is new; the spec writes the type out, and clippy's `type_complexity` (under `-D warnings`)
  rejects it spelled out in the closure's return type. `PruneHook` (which names
  `EngineInner`) moved to `index/maintain.rs`. `set_index_prune_hook` keeps its signature and
  wraps the caller's hook in a closure holding `self.weak` that upgrades it with
  `expect("the engine is alive during its own prune")` and calls the hook with the upgraded
  engine; the pass calls `hook(&seqs)` at the same point, under the same `std` mutex, poison
  ignored as before. Storage (the index's shared state), lock scope and lifetime (until
  replaced or the index's state is dropped) are today's; the closure holds a `Weak`, so no
  reference cycle. Pins: the 13 tests of `tests/index.rs` (the hook tests among them) and
  `per_row_prune_matches_p0_dirty_set` (its racing seeds commit from the hook); the loom
  library build; the ci profile (1 344 passed).
- **B11.** `LoadOptions { load: bool, max_codes: u32, work_batch: usize }` in `loaded.rs`
  (which moves as `recovery`), built by a private `load_options(&EngineConfig)` in
  `recovery.rs` from `test_load_representations()`, `test_max_index_codes()` and
  `test_work_batch().max(1)`, the three accessors the module called. `load`, `load_one` and
  `end_replay` take `&LoadOptions` instead of `&EngineConfig`; `end_replay<R: RowSource +
  ?Sized>(…, authority: &dyn Fn(TableId) -> std::sync::Arc<R>, opts, …)` (`std`'s `Arc`);
  recovery's call is unchanged apart from the options (`R` is inferred as `dyn
  TableReader`). `loaded.rs` names neither `EngineConfig` nor `TableReader` (doc comments
  aside). The same values at the same points: `max(1)` was applied per settled writer and is
  now applied once (a pure function of an immutable configuration). **Not in the spec's
  text:** `load` and `load_one` take the options too (they read the other two fields).
  Pins: `tests/persisted_recovery.rs` and `tests/persisted_crash.rs` (18 passed); the loom
  library build; the ci profile (1 344 passed).
- **Item 2 status.** Commits `4484504` (B4), `b7ff2df` (B5), `5bd1870` (B6), `cbe3cab` (B7
  test), `044d56c` (B7), `e8a4037` (ADR-0024, late for B6), `c54438a` (B8, with ADR-0016 and
  0035), `13c6c99` (B9), `9c6701b` (B11), local only (not pushed). Before each code commit:
  `cargo fmt --check`, both clippy runs, `check-disallowed.sh`, `cargo doc -D warnings`, the
  ci profile (1 343 passed before B7's test, 1 344 after; 57 skipped each time), and the
  loom library build under `-D warnings`. After B8 and at the end: the loom command, 43
  tests (3 + 40), warning-free. At the end: `cargo doc --all-features -D warnings` passes;
  `grep -rn as_any_mut crates/` is empty (criterion 8). Not run for item 2: the full checks
  of the done gate (the full nextest, the differentials in release, the tiny and column
  configurations, the crash campaign), which belong to the batch's done gate.

### Item 3 (B10, B13, B14, B15), 2026-11-28

- **B10.** `IndexWriter::install_panic` is gated on `feature = "testing"` (was `#[cfg(test)]`)
  and private (was `pub(super)`); `IndexWriter::set_install_panic(&mut self, on: bool)`
  (`testing`-gated, with the neighbours' `cfg_attr(any(not(test), loom), allow(dead_code))`)
  sets it; the prune install's assertion is gated the same way. `injection_point`, `INJECT`,
  `with_injection` and `INJECTED_PANIC` are untouched. **Difference from the spec's text:**
  the setter is `pub(crate)`, not `pub` (the writer is `pub(crate)` until B16/I3, as for
  item 2's items). **Edited site, not a named pin:**
  `a_panic_in_a_prune_install_disconnects_the_index` set the field through `with_writer` and
  calls the setter. Pins: `panic_injection_disconnects_and_rebuilds_the_index`,
  `a_panic_in_apply_disconnects_only_that_writer`, `exhausted_value_codes_disconnect_the_index`
  and the edited test (4 passed); the loom library build; the ci profile (1 347 passed).
- **B13, the pins.** The spec's list as one nextest filter over `rizzdb-txn`, `rizzdb-query`
  and `rizzdb-bench`: `facet_histories_match_the_model_on_every_storage` (`tests/differential.rs`),
  `facet_sel_multi_completes_and_equals_single_column_indexes` (`rizzdb-bench`'s
  `tests/experiments.rs`), the binaries `tests/facets.rs`, `tests/facet_cross_check.rs`,
  `tests/facet_positions.rs`, `tests/read_errors.rs`, and for "the facet tests of
  `rizzdb-query`" its binaries `facet_paths`, `facet_bands`, `bitmap_planner` and
  `differential` (the last two drive the bitmap scan and the estimates through the planner,
  with a facet-capture hook) and the unit tests of both libraries whose name contains
  `facet`: 93 tests. Run before B13 (at `4811eee`) and after each of its commits, in debug and
  `--release`, each in the default configuration, with `RIZZDB_LSM_TINY=1` and with
  `RIZZDB_STORAGE=column`:

  | Tree | debug default | debug tiny | debug column | release default | release tiny | release column |
  | --- | --- | --- | --- | --- | --- | --- |
  | before (`4811eee`) | 93 passed | 93 | 93 | 93 | 93 | 93 |
  | B13 1/2 (`d49add0`) | 93 passed | 93 | 93 | 93 | 93 | 93 |
  | B13 2/2 (`78154b6`) | 93 passed | 93 | 93 | 93 | 93 | 93 |

  No failure in any run (debug about 110 s each, release about 11 s plus the build).
- **B13, commit 1 (plan and sets).** `FacetPlan::new(table: &TableDef, r, index_def: &dyn
  Fn(IndexId) -> Result<IndexDef>) -> Result<FacetPlan>` is today's `facet_plan` body with the
  two catalog lookups replaced by its arguments; `FacetSets::new(plan, r, roots)` builds `F`
  and the selections' sets from the captured roots. The transaction's `facet_plan(r) ->
  Result<(TableDef, FacetPlan)>` looks the table up first and passes `index_def` over the
  snapshot's catalog (the same lookup, `.cloned()` for `.clone()`); `facet_sets` keeps the
  capture loop with the facet-capture hook and `facet_root_captures`, then calls
  `FacetSets::new`. **The one difference the spec names:** the second lookup of the table
  definition in the counts, the bitmap scan and the candidates is gone; they use the table
  the plan step looked up (same snapshot catalog, so the same definition, and it had
  succeeded before any index lookup). `facet_plan_only` drops the `(table, plan)` pair: the
  same work as before (the old `facet_plan` cloned the table too).
- **B13, commit 2 (counts, scan and candidates).** In `facets.rs` (the file I4 moves from,
  so no new file): `OwnRow<'a> { id: RowId, row: Option<&'a Row> }`; `FacetRoots` (an alias of
  the captured roots' map); `facet_counts<R: RowSource + ?Sized>(plan, sets, r, table,
  read_ts, own, rows: &dyn Fn() -> Result<std::sync::Arc<R>>) -> Result<FacetCounts>` (the
  spec's signature); `bitmap_scan<R>(plan, sets, s, table, read_ts, own, rows) ->
  Result<ScanRows>`; `facet_candidates(plan, sets, r, own) -> Vec<RowId>`;
  `bitmap_estimate(roots, s, own) -> Option<Estimate>`; `facet_candidates_estimate(plan, roots,
  r, own) -> Estimate`; `images(own)` (the write set's images for a merge) and a private
  `own_set(own)` (`W`). All `pub(crate)` until B16/B17. The transaction keeps the read guard,
  the lookups, both capture loops (`facet_sets`, `estimate_roots`) with their hook and
  counters, the write-set walk (`own_rows`, replacing `own_of`: per row its image, `None` for
  a delete; every row still counts in `W`), the fetch from the store
  (`fetch_from_store` in the scan; the candidates' projected `multi_get` of the caller's
  columns, as before not through `fetch_from_store`), the merge and `count_index_scan`.
  `RowSource::columns` is now called by the counts' and the scan's rechecks (the same
  projected `multi_get` with `.into_batch().expect("a projected read")`, through B6's
  adapter); its `#[allow(dead_code)]` is gone. The call sites name `R` (`::<dyn
  TableReader>`). The fixed points: the reader closure is called only when the recheck set is
  not empty (counts) or a dirty candidate exists (scan), as `reader_of` was; `count_index_scan`
  runs after `facet_counts` returns and, in the scan, after the fetch from the store, so a
  failed read counts nothing; the counts report the rechecked rows only in `rows_fetched`.
  **Differences from the spec's text:** (a) the scan returns `ScanRows { ids, own, committed,
  rechecked, passed }` (the rows to fetch, the own rows that meet every condition, and the
  three figures the transaction gives `count_index_scan`, with today's conversions), since
  the fetch, the merge and the counter stay in the transaction; (b) the candidates take no
  table, timestamp or reader: their only read is the fetch from the store, which the spec
  leaves to the transaction; (c) the estimates take the captured roots, not sets (they never
  built sets), and `bitmap_estimate` no plan; (d) **the debug assertions** of the candidates
  (condition columns among the fetched ones) and the estimates (the planner asks only valid
  requests) moved into `FacetPlan::debug_assert_fetches_conditions(r, columns)` and
  `FacetPlan::of_estimate(plan, what) -> Option<FacetPlan>`, which the transaction calls at
  their old points, before the root capture, with unchanged messages (the estimates' text is
  `what` followed by the error, the same string): inside the algebra functions, which run
  after the capture, a failing assertion would have fired after the capture's hook calls and
  counter, and not at all when the capture fails, a debug-only run-time difference the spec
  does not name. **Pure steps reordered** (no read, lock, counter or error in between): the
  scan filters the own rows by the conditions before the fetch from the store instead of
  after it; the estimates collect the own rows as a `Vec` and count them (`own_of(..).len()`
  before). ADR-0032 is not amended here: ADR-0041's header puts its amendment (symbols for
  line numbers; the algebra changes crate) at the move, I4. Lines: the transaction's part of
  `facets.rs` is 191 production lines (cap 230), the request types and the algebra 539.
- **B14.** `OrderedIx::of_table` is the free function `ordered::ordered_of_table(catalog,
  version, def) -> Vec<OrderedIx>` (`pub(crate)`), the same body with `OrderedIx::new` for
  `Self::new`, placed above `ordered.rs`'s `impl Txn` block (the part that stays, "What
  stays"); `OrderedIx` no longer names `Catalog`. Its one caller, `Txn::ordered_of`, names it.
  Pins: `ordered_index_histories_match_the_model_on_every_storage`,
  `ordered_index_queries_match_the_reference_on_every_storage` and the 39 tests of
  `tests/ordered_indexes.rs` (41 passed, debug); the loom library build; the ci profile (1 347
  passed).
- **B15, the negative test, written and run before the cut** (`index/tests.rs`):
  `the_freshness_check_reports_a_flipped_bit`. Eight rows are committed **before** the
  attach, so the handover build leaves D empty (with the commits after the attach the check
  fails before any flip, as its doc says: a commit's D keeps rows a fresh build has clean);
  `check_bitmap_index_fresh` returns `Ok`; then row 0 (clean, value 0) gains the bit of value
  2 behind the writer's back (`insert_bit` under the commit section) and the check's error
  names `index 0 position 0` and "differs from a fresh build". Passed at `bc995b8` plus the
  test (committed alone, `415914d`); the ci profile 1 348 passed.
- **B15, the cut.** `compare_with_fresh(writer: &IndexWriter, fresh: &IndexWriter, index:
  IndexId, ts: Timestamp) -> std::result::Result<(), String>` (`testing`-gated, `pub(crate)`)
  in `index/check.rs` (which moves as `check`), outside the `EngineInner` block: the `upto`
  bound, the position-count check and the per-position image and counter comparison, the
  statements and messages of before (`i` renamed `index`). `check_bitmap_index_fresh` keeps
  the index lookup, `visible_ts`, the fresh `IndexBuild`, the commit section, the recheck of
  `visible_ts` and the writer lookup, then calls it. Pins: the new test; the 10 tests of
  `rizzdb-bench`'s `tests/crash_loop.rs` (with the new test, 11 passed); the crash campaign
  (`scripts/crash-campaign.sh 1 <scratch>`: seeds 1–50 × {reference, lsm, column} × {0, 50 %}
  async, `release-checked` with `verify`, on `415914d` plus the uncommitted cut, the tree
  `e02ef21` commits: **300 runs, 300 passed**, 408 s); the ci profile (1 348 passed).
- **Item 3 status.** Commits `4811eee` (B10), `d49add0` (B13 1/2), `78154b6` (B13 2/2),
  `bc995b8` (B14), `415914d` (B15 test), `e02ef21` (B15), local only (not pushed). Before
  each code commit: `cargo fmt --all --check`, both clippy runs, `check-disallowed.sh`,
  `cargo doc -D warnings`, the loom library build under `-D warnings`, the ci profile (1 347
  passed before B15's test, 1 348 after; 57 skipped each time). At the end: the loom command,
  43 tests (3 + 40), warning-free; `cargo doc --all-features -D warnings` passes. Not run for
  item 3: the full checks of the done gate (the full nextest, the differentials profile in
  release, the tiny and column configurations of the whole workspace), which belong to the
  batch's done gate (items 3–4); B13's own pins ran in all six combinations (above).

### Item 4 (B16, B17, B18), 2026-11-28

- **B16 (`6c904b4`), test-only.** Gates: the `cfg(all(test, not(loom)))` items of the
  testing surface became `cfg(all(feature = "testing", not(loom)))` (with
  `cfg_attr(not(test), allow(dead_code))` for the plain library built with the feature):
  `IndexWriter::{image, check_rules, check_rules_at}`, `exact_root`, `LiveRoot::arc`, and
  the loaded writer's test methods. `IndexWriter::{heap_bytes, root}` and
  `LoadedIndexWriter::{apply_replay, heap_bytes, root}` were ungated test-only methods (an
  `allow(dead_code)` with "tests"); they are now gated too (`root` on `feature = "testing"`,
  since the gated `image_at` and `compare_with_fresh` use it under loom as well). Behind the
  gate and `pub`: those, `WriterImage`, `exact_root_codes`, `compare_with_fresh`,
  `set_install_panic`, `IndexShared::prune_hook`. **Fields private again:** `IndexWriter`'s
  `stats`, `root`, `positions`; all of `PositionState`'s; `LoadedIndexWriter::writer`;
  `PruneCursor::in_row` and `InRow`; `LatestValues::pages` (and `PAGE`); `IndexWriter::new`
  is private. **Accessors added (all gated):** `PositionState::{codes, latest, dirty_since,
  dirty_values, bits, expected_bits}`, `IndexWriter::positions`, `LatestValues::page_bound`
  (for `compare_with_fresh`'s row bound), `PruneCursor::in_row` (a `bool`); the constructor
  `IndexWriter::for_tests` (gated on `feature = "testing"` without `not(loom)`: the loom
  models call it, B8's bullet); one mutator `IndexWriter::insert_stray_bit(p, value, seq,
  counted)` serving both `the_global_bit_count_catches_an_extra_bit_in_a_large_index`
  (counted) and `the_freshness_check_reports_a_flipped_bit` (not counted), so the spec's
  "bit mutator (`insert_bit` with `position_mut`)" needs no access to the root from a test;
  `IndexShared::test_row_code`, the gated wrapper of `row_code`. The loaded writer's
  `image`, `check_rules`, `writer_image_at` and `set_code_limit` moved from `check.rs` into
  `writer.rs` beside the type (its field is private). Test sites edited: about 40 in
  `index/tests.rs`, two in `index/loom_tests.rs`; `index_file_tests.rs` needed none (it
  already used `root()`, `image` and the plain data types). **Not as the spec's list says:**
  (a) `PositionRoot`'s fields and those of `LoadedIndex` and `LoadedPosition` get no
  accessors: they are `pub` fields of plain data types that the engine's production code
  reads (`read.rs`, `facets.rs`, recovery), so an accessor would have to be ungated, which
  the rule "none outside the gate" excludes; they cross the crate as `pub` fields. (b) The
  `LogWriter` family keeps its `#[cfg(test)]` until I3, where it moves into the index crate's
  `testing`: its loom models need it, and the only gate rule (c) of `check-disallowed.sh`
  allows besides `cfg(test)` is the feature alone, which would compile it into the plain
  library under loom now, before anything outside the crate needs it. (c) No accessor for
  the writer's statistics handle: no staying test reads it (the loom models keep their own,
  B8). (d) `IndexBuild::for_tests` (engine glue, stays in `rizzdb-txn`) and the invariant
  checks of `pmap` and `pbitmap` and `Candidates::contains` (used only by their own unit
  tests, which move with them) keep their `cfg(all(test, not(loom)))`. (e) `ValueCodes::limit`
  stays `pub(super)`: the writer's production code reads it (the code-limit errors, X6), not
  only the tests. Pins: the index test modules (`index::tests`, `index_file::tests`) in the
  ci profile (1 353 passed); the loom command, 43 (3 + 40), warning-free.
- **B17 (`f8d633d`).** `pub`, each with a doc comment (80 lines checked by a script: every
  new `pub` item has one), on what the engine's glue or the staying tests will call across
  the coming boundaries, all in private modules: the prune install step
  (`PRUNE_INSTALL_CONTAINERS`, `PRUNE_TRIGGER_MIN`, `PruneCursor`, `select_batch`,
  `Installed`, `InstallOutcome`, `install_step`), keep sets (`RowKeeps`, `Keeps`,
  `keeps_of`), roots (`PositionRoot`, `IndexRoot` and their methods, `position_mut`,
  `insert_bit`), the index file (`READ_SLICE`, `FIXED_LEN`, the header, position header,
  expectation and loaded types, `positions_of`, `read_index_file`, `write_index_file`,
  `write_index_file_buffered`, `LoadedIndexWriter::from_file`), the writer (`IndexWriter`,
  `PositionState`, `build_from`, `load`, `apply_mutation`, `replay_exact`, `settle_loaded`,
  `ROW_CHECK_VALUES`, `SettlePath`, `Settled`) and loaded writer (`LoadedIndexWriter`,
  `from_loaded`, `apply_replay_commit`, `settle`), the loading of representations
  (`loaded.rs`: `RepStates`, `Recovered`, `LoadOptions`, `LoadedRep`, `Ready`,
  `DerivedReport`, `load`, `derived_replay_from`, `rep_id`, `apply`, `end_replay`,
  `finish_report`), B13's facet algebra (`FacetPlan` with `new`,
  `debug_assert_fetches_conditions`, `of_estimate`; `FacetSets` with `new`; `FacetRoots`,
  `OwnRow`, `images`, `facet_counts`, `ScanRows`, `bitmap_scan`, `facet_candidates`,
  `bitmap_estimate`, `facet_candidates_estimate`), `RootCell` and `publish_to`.
  **Criterion 5:** every one is in a private module and `lib.rs` and the public modules
  re-export by name, so no public path is added (`authority`'s and `repr`'s re-exports are
  unchanged); `crates/rizzdb-query` and `crates/rizzdb-bench` are unchanged. **Kept
  `pub(crate)`, logged:** items of the public modules `locks` and `stream`'s methods of the
  publicly re-exported `Subscription` and `Published`: `Rollover`, `rollover`,
  `set_rollover`, `enter_commit_section`, `enter_cross_check`, `in_commit_section`,
  `ranked`, `Subscription::{new, with_locks, push, cancel, queued_mutations}`,
  `Published::without_patches` (they become `pub` and `#[doc(hidden)]` in the foundation at
  item 5, "The foundation move", row 117); `ordered_of_table` (B14) and `IndexBuild` (engine
  glue, stay); `install_prune`, `tables_bytes`, `codes_with_bits` (called inside the index
  code only). The rest of the crossing set (codes, shared and persist items the engine
  names) is found by the compiler at I2 and I3. `#[inline]` on the spec's list: `ranked`,
  `RankGuard::drop`, `LockClass::rank`, `LockStats::enabled`, `in_commit_section`, `enter`,
  `SectionGuard::drop`, `reports_work`, `MonoTime::{saturating_since, saturating_add}`,
  `IndexRoot::position`, the `RepControl` getters (`lifecycle`, `applied`, `epoch`,
  `rebuilds`, `retry_at`), `Subscription::disconnected`, `PBitmap::{contains, len}`. Pins:
  the no-feature clippy (`--lib --bins`), both documentation builds (`-D warnings`, with and
  without `--all-features`); the ci profile (1 353 passed); the loom command.
- **B18 (`acd330d`), test-only.** `index_file_tests.rs` keeps the tests that used an engine
  only for an index's shared state, header and expectation, now built directly:
  `shared(i)` (`IndexShared::new` with the definition the engine registers and a `Null`
  default), `header`, `expect`, `load`, `load_craft`. `let e = test_engine();` and the `&e`
  arguments are gone; nothing else in them changed (a script compared every moved and
  converted item, whitespace aside, with the version before). The tests that need an engine
  moved unchanged to `index_file_engine_tests.rs` (a second `#[path]` module of
  `index_file.rs`), which imports `Craft`, `valid`, `bitmap`, `names`, `T`, `INDEXES` and
  `SLOTS` from the decode module (`pub(super)`); **at I2** those crafting helpers must become
  reachable from `rizzdb-txn` (the engine file stays there): the index crate's `testing`
  module or a copy, decided then. **Added:** one engine test,
  `the_decode_fixture_is_the_engines_index_state` (the fixture's definition, defaults and
  positions equal the engine's for the three indexes), so the engine-free fixture cannot
  drift from what the decode tests replaced. Counts (nextest list):

  | File | before | after |
  | --- | --- | --- |
  | `index_file_tests.rs` | 32 | 20 (the decode rules X1–X11, truncations and bit flips, crafted files, the large file) |
  | `index_file_engine_tests.rs` | — | 13 (12 moved: the history proptest's two, replay and settle tests, the fixture files, the banded and seven-position round trips; 1 new) |

  The decode file names no engine type (`grep -n "Engine\|maintain\|begin(" ` is empty).
  Pins: the 33 tests; the ci profile (1 354 passed, 57 skipped).
- **Item 4 status.** Commits `6c904b4` (B16), `f8d633d` (B17), `acd330d` (B18), local only
  (not pushed). Before each: `cargo fmt --all --check`, both clippy runs,
  `check-disallowed.sh`, `cargo doc -D warnings`, the ci profile (1 353, 1 353, 1 354
  passed; 57 skipped each time), the loom command after B16 and B17. At the end: the loom
  command, 43 tests (3 + 40), warning-free; `cargo doc --all-features -D warnings` passes;
  `scripts/check-bench-plain.sh` passes (11 commands, `testing: off`). Not run: the full
  checks of the done gate (the batch of items 3–4).

### Item 5 (`rizzdb-base`: two move commits; the dependency lint), 2026-11-28

- **Preparation, four cuts before the moves (no move, no logic change).**
  - `042f673`, visibility: the items of `sync`, `locks` and `stream` that other modules
    call become `pub` (each already had a doc comment): the loom switch's re-exports and
    `lock`, `read`, `write`; `Rollover`, `rollover`, `set_rollover`, `SectionGuard`,
    `enter_commit_section`, `enter_cross_check`, `in_commit_section`, `RankGuard`, `ranked`,
    `assert_not_held`, `bucket`, `WaitHistogram::record`, `Timed` and `Timed::wait`,
    `LockStats`'s `read`, `write`, `lock`, `lock_ranked`, `lock_std`;
    `Subscription::{new, with_locks, push, queued_mutations, cancel}`,
    `Published::without_patches`. `#[doc(hidden)]` on the commit-section functions (with
    `Rollover`, its two functions and `SectionGuard`), `LockStats`'s lock functions and the
    methods of `Subscription` and `Published`. `Subscription::new` and
    `Published::without_patches` lose `cfg(all(test, loom))` (the spec's "The foundation
    move"). **Paths that existed between `042f673` and `472a290`:** `locks` is a `pub` module
    of `rizzdb-txn`, so these were reachable as `rizzdb_txn::locks::{Rollover, rollover,
    set_rollover, SectionGuard, enter_commit_section, enter_cross_check, in_commit_section,
    RankGuard, ranked, assert_not_held, bucket, Timed}` (and `WaitHistogram::record`,
    `LockStats`'s lock functions) for four commits; move 2 narrows the module to its six
    re-exports. Nothing outside `rizzdb-txn` used them (the lint's rule (b) and a `grep`).
    **Beyond the spec's list:** `Subscription::queued_mutations` is `doc(hidden)` too and in
    the lint.
  - `96b6779`, paths: the sites that reached foundation items through a bare module path
    (`locks::ranked` and the like in `build.rs`, `checkpoint_capture.rs`, `close.rs`,
    `maintenance.rs`, `retention.rs`, `storage.rs`; `locks::Timed`, `locks::SectionGuard`,
    `locks::enter_commit_section`, `locks::WaitHistogram`, `stream::…`, `cell::RootCell` in
    `lib.rs`; two in `lib_tests.rs`) name them by an import or a `crate::` path, so the moves'
    prefix rewrites apply. Paths to the six re-exported items are unchanged.
  - `c6efb74`, **not in the spec:** `#[doc(hidden)]` on the loom switch's two `pub use`
    lines. A trial of move 1 gave 802 `check-mir` differences, every one rustc printing
    `std::sync::atomic::Ordering` as `rizzdb_base::sync::Ordering` (the shortest public path
    once the module is another crate's; `check-mir` does not follow a re-export with two
    `cfg` bindings). Hidden re-exports are not chosen for printed paths; on the next trial
    none was left.
  - `c58d94a`, **not in the spec, test-only:** three `assert!(!crate::locks::in_commit_section())`
    (`the_commit_section_flag_ends_with_its_guard`, `retired_roots_are_dropped_after_the_commit_mutex`)
    stringify their path into the failure message, which the rewrite would change (two MIR
    differences in a trial); they call `in_commit_section()` through an import now. The
    function-local `use crate::locks::{rank, ranked}` of `lock_ranks_are_checked_in_debug_builds`
    is a module-level import under `cfg(debug_assertions)` (`check-move.py` rejected the
    function-local `use` of the inline module `rank`).
  - Each: `cargo fmt --check`, both clippy runs, `check-disallowed.sh`, `cargo doc -D
    warnings`, the ci profile (1 354 passed, 57 skipped each time); the loom command after
    `042f673` (43, warning-free).
- **The tool (decision log row 119, `c242ddd`).** With the two cuts, the trials left 1 and 2
  differences, all in `rizzdb-base`'s `test` configuration: `std::rt::panic_fmt` after,
  `core::panicking::panic_fmt` before (`SimClock::set`, `ranked::{closure#0}`,
  `assert_not_held::{closure#0}`). `std::rt::panic_fmt` is std's re-export of
  `core::panicking::panic_fmt`; rustc prints the core path in a crate whose code names
  `core` (`rizzdb-txn`'s tests, through `proptest!`), the std path otherwise (shown on a scratch
  crate: one `core::num::Wrapping` path flips the print; adding proptest, rand, stats_alloc or
  `rizzdb-log/testing` as dev-dependencies of `rizzdb-base` did not). The coordinator decided to
  fix the tool, not waive the verdict: `check_mir.py` compares exactly `std::rt::panic_fmt` as
  `core::panicking::panic_fmt` (counted; documented in the header); `panic_display` shows the
  same pair but occurs in neither move and stays a difference. Self-test cases
  `panic_fmt_printed_through_std_rt` (EQUAL) and `panic_display_printed_through_std_rt` (NOT
  EQUAL); 46 cases pass, `check-scripts.sh` passes (shellcheck not run). rust-src is not
  installed with the pinned toolchain; the header cites `library/std/src/rt.rs`.
  `99db85c` (trailer `phase-29c/4`) adds `index_file_engine_tests.rs` to `count-lines.sh`'s
  `test_files`: B18 had added the file without it, and every run had failed since.
- **Move 1 (`ba829e8`).** New member `rizzdb-base` (`[lints] workspace = true`, `loom` under
  `cfg(loom)`); `sync` (git mv, unchanged) and `clock` (items and 4 tests, unchanged).
  `rizzdb-txn` depends on it; its `sync` module is gone and 45 files say `rizzdb_base::sync::`;
  `clock.rs` keeps the public path as a re-export of `Clock`, `MonoTime`, `SimClock`,
  `SystemClock`. Trailers: `Move-Rewrites: crate::sync::=rizzdb_base::sync::@crates/rizzdb-txn/**,
  rizzdb_txn::clock::=rizzdb_base::clock::@crates/rizzdb-txn/src/clock.rs` (the second applies to
  resolved paths only: 130); `Move-Allow-Pub:` `clock`, `sync`, the 12 types `sync` re-exports,
  the four clock items.
- **Move 2 (`472a290`).** `locks` (items and 5 tests), `cell` and `stream` (git mv; its test)
  into `rizzdb-base`, which gains `rizzdb-core` and `rizzdb-log`. `enter` and `SectionGuard::drop`
  keep their statements, order and `cfg`s (ADR-0041 decision 6), unchanged text.
  `rizzdb-txn`'s `locks` re-exports exactly `BUCKETS`, `LockClass`, `LockStats`,
  `LockStatsSnapshot`, `WORK_BOUND` and `rank`; `rizzdb_txn::locks::WaitHistogram` (B2's path,
  row 117) is gone, `rizzdb_txn::WaitHistogram` stays. 42 rewrites: `crate::locks::` (by file,
  the moved `cell.rs` and `stream.rs` excepted), `crate::cell::`, `crate::stream::`; in the
  three moved files `rizzdb_base::sync::=crate::sync::` (glob `crates/rizzdb-*/src/X.rs`, which
  matches the old and the new path); resolved-path rewrites `rizzdb_txn::locks::` for
  `locks.rs`, `cell.rs`, `stream.rs` and `rizzdb_txn::stream::`, `rizzdb_txn::cell::`.
  `Move-Allow-Pub:` the three modules and the six re-exported items. The pins
  `entering_the_commit_section_resets_the_rollover_state`,
  `leaving_the_commit_section_resets_the_rollover_state` and
  `publish_drops_cancelled_and_full_subscriptions` are `rizzdb-base` unit tests now (they pass;
  10 tests in the crate).
- **Verdicts.** The `check-mir` runs were made on `git commit-tree` objects with the same
  trees and parent trees as the commits (compared equal before each commit).

  | Commit | `check-move.py` | `check-mir.sh --no-mir-inline` | inlined release |
  | --- | --- | --- | --- |
  | `ba829e8` (move 1) | MOVE (.rs only; 4 other files) | EQUAL (14 378 items, 2 crates × 4; 457 `panic_fmt` paths normalised; 194 s, 3.2 GB removed) | 6 to be explained |
  | `472a290` (move 2) | MOVE (.rs only; 2 other files) | EQUAL (14 378 items, 2 crates × 4; 460 normalised; 215 s, 3.6 GB removed) | 12 to be explained |

- **The inlined-release differences, explained** (each body compared statement by statement
  with locals, blocks and allocations renumbered and `let`, `debug`, `scope` and storage
  lines left out; every remaining difference is listed). A callee that changed crate is now
  inlined where it was called before, because the MIR inliner gives a cross-crate `#[inline]`
  (or small generic) callee its hint; no call to anything else, constant or operator differs.
  - Move 1: `build_step`, `flush_step` (`lsm::flush`): the derived `PartialOrd::partial_cmp`
    of `MonoTime` (a derive, `#[inline]`) inlined to a `Cmp` of the two `u64`s;
    `wait_index_ready`, `admit_storage`: that and `MonoTime::saturating_add` (B17's
    `#[inline]`) inlined; `help`: `MonoTime::saturating_since` inlined; `ddl::drop_index`:
    `sync::write` (generic, now another crate's) inlined to `RwLock::write` with the poison
    match, and `CommitGuard::set_kind` inlined.
  - Move 2: `build_step`, `checkpoint_run_with`, `try_checkpoint`, `compact_all`,
    `write_checkpoint`, `flush_oldest`, `flush_step`, `checkpoint_step`: the call of `ranked`
    (empty in release, B17's `#[inline]`) is gone, inlined; `open::from_parts`: `RootCell::new`
    inlined to the struct literal (`rank: 9`, `rank::ROOT`), and the `Vec` of subscriptions
    printed with `Subscription`'s new path; `CommitGuard::mark_wal`, `deref`, `deref_mut`: the
    same statements; the inlined `Timed::deref`'s `expect` message ("held until dropped")
    appears as a second allocation of the same bytes.
- **Dependency lint (`186dce6`).** `check-disallowed.sh`: (a) direct normal, dev and build
  edges of every member from `cargo metadata --no-deps` (every target): only `rizzdb-txn`
  depends on `rizzdb-index`, only `rizzdb-index` and `rizzdb-txn` on `rizzdb-base`, a crate's dev
  edge to itself excepted; the run fails when no `rizzdb-txn -> rizzdb-base` edge is listed.
  (b) No code of `rizzdb-query` or `rizzdb-bench` calls the hidden methods (the list above and
  `queued_mutations`). Fixtures `tests/fixtures/deps/edges.txt` (6 of 6) and `hidden_calls.rs`
  (11 of 11). A planted `rizzdb-base` dependency of `rizzdb-query` and a planted `s.cancel()` in
  `rizzdb-query/src` each fail it (removed). **Rule (b)'s limit:** it is textual; distinctive
  names (`cancel`, `with_locks`, `queued_mutations`, `without_patches`, `lock_ranked`,
  `lock_std`) are flagged on any receiver, generic ones (`new`, `push`, `read`, `write`,
  `lock`) only in a path through the type, so `sub.push(r)` on a value is not seen; neither
  crate names `Subscription`, `Published` or `LockStats` today.
- **Docs (`e2cd671`).** The README's crate count, history sentence and a `rizzdb-base` row; three
  loom-model `//!` docs and a `Cargo.toml` comment say `rizzdb_base::sync`.
- **The loom command.** No loom test moved (the foundation's tests are
  `cfg(all(test, not(loom)))`), so `AGENTS.md`'s and `ci.yml`'s command is unchanged: 43 tests
  (3 + 40), warning-free, after each move.
- **Lines.** `rizzdb-base`: 803 production lines (`count-lines.sh`), of which 5 are new (the
  `mod` lines of `lib.rs`); about 798 moved (spec estimate 770). `rizzdb-txn`: 20 842 after.
  New in `rizzdb-txn`: the two re-export files (`clock.rs`, `locks.rs`, 2 lines).
- **Item 5 status.** Commits `042f673`, `96b6779`, `c6efb74`, `c58d94a` (cuts), `c242ddd`
  (tool), `99db85c` (count-lines, item 4's), `ba829e8`, `472a290` (moves), `186dce6` (lint),
  `e2cd671` (docs), local only. Before each code commit the per-push checks (ci profile 1 354
  passed, 57 skipped each time; the known real-time `rizzdb-log` test did not fail). At the end:
  `cargo doc --all-features -D warnings` passes; `scripts/check-bench-plain.sh` passes (11
  commands, `testing: off`); `cargo check -p rizzdb-base --all-targets` passes without warnings;
  `scripts/check-scripts.sh` passes. Not run: the full checks of the done gate (the batch's
  own). `rizzdb-base` is not in `AGENTS.md`'s "each crate alone" list (not asked; it was checked
  alone here).

### Item 6 (`rizzdb-index`: I1, I2), 2026-11-28

- **Preparation 1 (`bfd85ea`), visibility and docs.** `pub` on what I1 and I2 move and the
  engine names (the commit message lists them; all in private modules, so no public path of
  `rizzdb-txn` changes); doc comments on the fields and variants that had none; doc links
  from the moving files to the writer (which stays until I3) as code spans.
- **Preparation 2 (`48b76fe`), a move inside the crate.** `Indexes` to `index/maintain.rs`,
  `LoadedIndexWriter::from_file` to `index/writer.rs`. `check-move.py` MOVE (with a
  resolved-path rewrite for the re-export of `Indexes`); `check-mir.sh` EQUAL (13 497 items,
  1 crate x 4 configurations, 187 s, 3.3 GB removed).
- **I1, first attempt (2026-11-28): stopped at `check-mir`.** Candidate `c539999a94f8`:
  `check-move.py` MOVE; `check-mir.sh` NOT EQUAL, 39 differences, all the nested closure path
  `{closure@rizzdb_index::pbitmap::PBitmap::iter::{closure#0}::{closure#0}}` that the tool did
  not normalise; the tool was fixed by the coordinator (`8e5dd87`, decision log row 122). The
  same attempt found that the decode tests of `index_file_tests.rs` build their writer through
  `LoadedIndexWriter`, so they move at I3 (row 122).

### Item 6, continued (2026-11-29)

- **I1 (`1f56176`).** The saved move (`git stash`, unchanged): new member `rizzdb-index`
  (`roaring`; dev `rizzdb-seed`, `proptest`, `rand`, `rand_chacha`; `[lints] workspace =
  true`) with `pub mod pmap` and `pub mod pbitmap` (`git mv`, byte-identical, their unit tests
  with them; `pmap::tests::grows_and_drains` keeps its name); `rizzdb-txn` depends on it and
  its four users (`facets.rs`, `index/root.rs`, `index/writer.rs`, `index_file.rs`) name
  `rizzdb_index::{pmap, pbitmap}::`. 9 rewrites, `Move-Allow-Pub: pmap pbitmap`.
- **Preparation for I2, three commits (no move, no logic change).**
  - `c85ce84`: (a) the bare module paths to `persist` and `root` items (`checkpoint_capture.rs`
    14, `open.rs`, `accessors.rs`, `maintenance.rs`, `lib.rs`'s two `pub use root::Lifecycle`)
    become `crate::` paths, as item 5's `96b6779`; (b) test-only: `index_file_tests.rs` and
    `index_file_engine_tests.rs` were children of `index_file.rs` (`use super::*`, reaching its
    private imports too) and are declared at the crate root (`mod index_file_tests`, `mod
    index_file_engine_tests`, same `cfg`), import `crate::index_file::*` and the names they
    used through the parent's imports; the engine half names the decode half's helpers by
    `crate::index_file_tests::`. Test counts unchanged.
  - `3f9a541`: two doc links become code spans (`ValueCodes` -> the private `VALUE_PAGE`;
    `write_index_file_buffered` -> the `testing`-gated `write_index_file`): rustdoc documents
    the modules once they are public modules of `rizzdb-index`, and both failed `cargo doc -D
    warnings` in a trial.
  - `9a3be24`: four paths whose prefix names a module that does not move whole, so no prefix
    rewrite can map them (`check-move.py` rejected them in a trial): `crate::clock::` in
    `root.rs` -> `rizzdb_base::clock::` (a rewrite naming `rizzdb_base` also made the tool
    resolve the loom switch's re-exports on one side only, 108 false differences);
    `super::IndexRoot` in `index/shared.rs` -> `super::root::IndexRoot`;
    `crate::index::IndexRoot` in `index_file.rs` and `persist.rs` ->
    `crate::index::root::IndexRoot`, with `pub(crate) mod root` in `index.rs` (private before);
    `crate::repr::RepId` in `persist.rs` -> `crate::root::RepId` (its definition).
  - `aaa4e69` (after the first `check-mir` run of I2, test-only): two assertions,
    `matches!(…, crate::root::Root::Empty)` in
    `a_panic_in_the_attach_disconnects_instead_of_poisoning` and
    `a_panic_in_apply_disconnects_only_that_writer`, stringify the path that the move rewrites
    (two `check-mir` differences); they name `Root::Empty` through an import (as `c58d94a`).
  - Each: `cargo fmt --check`, both clippy runs, `check-disallowed.sh`, `cargo doc -D warnings`,
    the ci profile (1 368 passed, 57 skipped each time).
- **I2, first attempt: stopped at `check-mir`.** The move as the spec's I2 row lays it out
  (below) was `check-move.py` MOVE and `check-mir.sh --no-mir-inline --inlined-release-report`
  NOT EQUAL: 25 differences, after `aaa4e69` **23** (6 dev, 6 release, 11 testing; none in
  `test`), **none a code difference**. Every `-`/`+` pair (115 lines) differs only in how
  rustc prints three `roaring` types, `roaring::RoaringBitmap` ->
  `roaring::bitmap::RoaringBitmap`, `roaring::bitmap::Iter` -> `roaring::bitmap::iter::Iter`,
  `roaring::bitmap::IntoIter` -> `roaring::bitmap::iter::IntoIter`, in the iterator types of
  `bitmap_scan`, `facet_candidates`, `facet_counts`, `committed_matches`,
  `facet_counts_unguarded`, `from_loaded` and, with `testing`, `index_dirty_rows`,
  `image_at`, `check_rules_at`, `check_derived_files_with`. Cause, shown by a trial: after the
  move no library code of `rizzdb-txn` names `roaring` (its last user, `index_file.rs`, moved;
  only the test file `index_file_tests.rs` still does, hence nothing in `test`), so rustc
  loads `roaring` only as a dependency of `rizzdb-index` and prints its types by their
  definition path instead of the re-export path. A trial object with `use roaring as _;` in
  `rizzdb-txn/src/lib.rs` was EQUAL (13 497 items, 2 crates x 4 configurations). Saved outputs
  (session scratch directory `scratchpad/29c-6/`): `I2-check-mir-c1.txt` (the 23, candidate
  `63ec479`), `I2-check-mir-c2.txt` (the trial with the line, EQUAL), `02-I2-check-mir-1.txt`
  (the first 25, before `aaa4e69`). The coordinator's decision (row 123): no tool change and
  no waiver; three commits, so that the move is EQUAL as built.
- **`8252a32`, preparation (a no-op).** `use roaring as _;` in `rizzdb-txn/src/lib.rs` with a
  comment (the library already named `roaring`). Per-push checks pass.
- **I2 (`5c2536f`).** `rizzdb-index` gains `rep` (`root.rs`), `root`, `codes`, `shared`
  (`index/{root,codes,shared}.rs`), `file` (`index_file.rs`) and `persist` (with its unit
  tests), all `git mv` and unchanged but for the paths between moved modules; dependencies
  `rizzdb-core`, `rizzdb-log`, `rizzdb-base`, `crc32c`; a `testing` feature that
  `rizzdb-txn/testing` enables, and the self dev-dependency with it. `rizzdb-txn`: `index.rs`'s
  globs of `codes`, `root`, `shared` name the new modules (same reach, "as in the source"),
  `repr.rs` re-exports `RepId` from `rizzdb_index::rep`, `Lifecycle`, `SyncLifecycle`,
  `IndexStats` keep their public paths; 36 rewrites (by file), `Move-Allow-Pub: codes file
  persist rep root shared`. The `use roaring as _;` line is untouched. Per-push checks pass
  (1 368 passed, 57 skipped).
- **`5bb7632`, follow-up (not a move).** The `use roaring as _;` line goes, and `roaring`
  moves from `rizzdb-txn`'s `[dependencies]` to its `[dev-dependencies]` (only
  `index_file_tests.rs` names it). This commit changes only how rustc prints the three
  `roaring` types above (the 23-difference class); that was shown by the two trials (the
  outputs above), not by a `check-mir` run on this commit. `check-disallowed.sh` passes (79
  edges; `rizzdb-txn`'s outgoing edges lose `roaring`). Noticed, not changed: `crc32c` is in
  the same position (since I2 only the test file `lsm/colscan_tests.rs` names it in
  `rizzdb-txn`), still a normal dependency.
- **Verdicts.**

  | Commit | `check-move.py` | `check-mir.sh --no-mir-inline` | inlined release |
  | --- | --- | --- | --- |
  | `1f56176` (I1) | MOVE (.rs only; 4 other files) | EQUAL (13 497 items, 2 crates x 4; 173 s, 3.4 GB removed) | 2, explained below |
  | `5c2536f` (I2) | MOVE (.rs only; 3 other files) | EQUAL (13 497 items, 2 crates x 4; 212 s, 4.1 GB removed) | 3, explained below |

  The first `check-mir` run of `1f56176` failed for lack of disk space (every build "No space
  left on device"); the run above is the second, after `target/debug/incremental` was removed.
- **The inlined-release differences, explained** (statement by statement, locals, blocks and
  allocations renumbered, the moved modules' paths mapped, `let`, `debug`, `scope` and storage
  lines left out; for I2 from a second, release-only run with `--keep`, since the report cuts
  each diff at 30 lines):
  - I1, `facet_counts`: every statement and call equal, the closure of `Candidates::iter`
    printed by path; the allocation dump lists one more 16-byte allocation of identical bytes
    (first word 0, the rest uninitialised: an empty `BTreeMap`'s root `None`), the second
    allocation of the same bytes item 5 saw.
  - I1, `Txn::facet_candidates_unguarded`: the call of `FacetPlan::debug_assert_fetches_conditions`
    (a `debug_assert!`, empty in release, in `facets.rs` on both sides) is inlined after the
    move, called before; nothing else differs. Neither function changed; the inliner's decision
    for this same-crate callee changed with the crate's contents (the `pmap` and `pbitmap`
    functions left it). Adding `-C metadata` values to the "before" build did not change its
    output, so the order of def-path hashes is not the cause; rustc's source is not installed
    with the pinned toolchain (no rust-src), so the exact rule was not read.
  - I2, `IndexWriter::new::{closure#0}` (the `PositionState` constructor of `new`): the same
    statements and the same one call (`ValueCodes::new`); the three empty `BTreeMap` roots
    (`None`) are printed from two 16-byte allocations of identical bytes instead of one, the
    class above.
  - I2, `EngineInner::from_parts`: the same 48 calls but one: `RepControl::epoch` (moved to
    `rizzdb_index::rep`, body `self.epoch.load(Ordering::Acquire)`) is inlined after the move,
    an `atomic_load::<u64>` of field 2 (`epoch`) with `Acquire`, called before; the
    `PersistState { .., epoch }` and `RepPersist::set` that follow are the same, in a block
    printed later; the rest is local renumbering.
  - I2, `LoadedIndexWriter::from_file`: the same operations in the source's order
    (`read_index_file`, the header's clone, `file_name`, `from_loaded`, `map_err`, `?`): after
    the move, the derived `IndexFileHeader::clone` (now another crate's) is inlined, field
    copies and a `Vec<PositionHeader>::clone` call, and the `map_err` closure
    `|reason| corrupted(&name, reason)` is inlined, a direct `corrupted::<String>` call;
    before, both were calls (`<IndexFileHeader as Clone>::clone`, `<{closure} as
    FnOnce>::call_once`). Blocks are printed in another order. Neither function changed; as
    for I1, the inliner's decisions changed with where the callees live, not with any body.
- **The loom command.** No loom test moved (I1's and I2's modules have none), so `AGENTS.md`'s
  and `ci.yml`'s command is unchanged: 43 tests (3 + 40), warning-free, at `5bb7632`.
- **Single-crate checks, README.** `cargo check -p rizzdb-index --all-targets` in `AGENTS.md`'s
  list and CI's loop (`8253825`; it passes without warnings); the README counts eight crates
  and has a `rizzdb-index` row, updated for I2 in this log's commit.
- **Lines** (`count-lines.sh` at `5bb7632`). `rizzdb-index`: 2 069 production lines (803 after
  I1), 548 test lines; `rizzdb-txn`: 18 789 (20 050 after I1, 20 842 after item 5). Moved by
  I1 and I2: about 2 060 production lines (the new lines are the `mod` lines and the crate
  doc; spec estimate 2 300).
- **Tests** (ci profile, per crate): `rizzdb-index` 13 (the unit tests of `pmap`, `pbitmap` and
  `persist`), `rizzdb-txn` 631 (644 before I1); total 1 368 unchanged, 57 skipped.
- **Disk.** `target/debug` grows to about 26 GB across the feature sets of the checks;
  `target/debug` and `target/loom` were removed twice inside `/home/user/rizzdb/target` to
  leave room for `check-mir` (about 4 GB per run).
- **Item 6 status: `Implemented`.** Commits `1f56176` (I1), `c85ce84`, `3f9a541`,
  `9a3be24`, `aaa4e69`, `8252a32` (preparation), `5c2536f` (I2), `5bb7632` (follow-up),
  `8253825` (CI, README), `a54168f` and this log's commit (docs); local only.

### Item 7 (`rizzdb-index`: I3, I4; the closing commit; ADR amendments; the latency report), 2026-11-29

- **Preparation for I3 (no move, no logic change).**
  - `bd3f1d8`, test-only: the engine tests of `synchronous.rs` and `handover.rs` are the
    modules `synchronous` and `handover` of a crate-root test module `sync_tests.rs` (the
    spec's "a `sync_tests.rs` beside `handover.rs`"), with explicit imports for `use super::*`;
    `EngineInner::restart_after_overflow` is `pub(crate)` (two handover tests call it). Test
    names change (`synchronous::tests::x` -> `sync_tests::synchronous::x`), counts do not. The
    engine half of the index-file tests gets a copy of the decode fixture, so that
    `index_file_tests.rs` moves whole (B18's "the index crate's testing module or a copy,
    decided then"; the copy goes again in `e48b7b3`).
  - `fa46e98`, an in-crate split: `check_bitmap_index_fresh` (the engine half of `check.rs`;
    review of item 3, note 7) to `index/maintain.rs`; `put_row` (`authority.rs`) and `bump`
    (`index.rs`) to `index/writer.rs`, which calls them. `check-move.py` MOVE with a
    resolved-path rewrite `rizzdb_txn::authority::=rizzdb_txn::index::writer::` scoped to
    `authority.rs` (its kept `pub(crate) use` of `put_row` is otherwise reported as naming a
    path in the split that its items had outside it); `check-mir.sh` EQUAL as built (12 175
    items, 1 crate x 4).
  - `dd50537`, visibility, docs, gates, paths (the commit message lists them): `pub` on what
    I3 moves and the engine names; `IndexWriter::install_prune` a `testing`-gated wrapper of
    the private `install_prune_inner`; the test writer family gated on `testing` (B16 deferred
    it), `pub` and documented, its positional read with a `// slot:` marker; links to engine
    items and to private writer items code spans; every name the moving files use imported from
    its defining module, the handover loom model's `use super::*` explicit. Found by two trial
    moves (their `check-move.py` and `rustdoc` reports drove the list).
  - `8ca98ed`: `use roaring as _;` in `rizzdb-txn`'s library (and `roaring` a normal dependency
    for it), row 123's pattern in the other direction: the first I3 candidate was NOT EQUAL on
    8 bodies (`from_loaded`, `image_at`, its closure, `check_rules_at`), only the printing of
    three `roaring` types, which `rizzdb-txn` (naming no `roaring` path since `5bb7632`) printed
    by definition path and `rizzdb-index` prints by re-export path.
  - `6455a08` (an in-crate split, `check-move.py` MOVE, `check-mir.sh` EQUAL as built, 12 212
    items), `bb59d19`, `40ac2b9` (test support only): the second and third candidates were
    NOT EQUAL on 6, then 2 bodies in `test` and `testing`, the promoted `&&str` constants of
    the test writer's two `assert!(…, "{}", INJECTED_PANIC)` and its hook's `static ONCE`.
    `check-mir` keys a nested body (a promoted constant, a static, which print their own path)
    by the parent module's mapping (`rizzdb_txn::synchronous` -> `rizzdb_index::sync_rep`), not
    by the module's own (`synchronous::testing` -> `rizzdb_index::testing`, which its path map
    shows and applies to the functions). The module is its own file first (so I3 renames the
    file); the two messages are formatted from a local (the same text, nothing promoted); the
    `Once` is `QUIET_ONCE` in `synchronous.rs` beside `INJECTED_PANIC`, whose mapping is the
    parent rule's. No behaviour changes; the alternative was a tool change, not made.
- **I3 (`a93268a`).** `rizzdb-index` gains `sync_rep` (`synchronous.rs`, with its two loom
  models), `attach` (`catch_up`, `try_attach`, `Attach`, `drop_subscription`,
  `FORCED_ATTACH_FACTOR` and the handover's two loom models, from `handover.rs`), `writer` and
  `writer::prune` (with `put_row`, `bump` and B8's step), `keep`, `source`, `check`,
  `recovery` (`loaded.rs`), `testing` (the test writer family) and the test module
  `file_tests` (`index_file_tests.rs`, the 20 decode tests, row 122); `loom` under `cfg(loom)`.
  `AGENTS.md` and `ci.yml` run the loom command with `-p rizzdb-index` in this commit. ADR
  amendments in this commit (`check-move.py` reads docs beside a move as "other files"): 0016,
  0022, 0024, 0031, 0035. 48 rewrites (by file and for resolved paths) and one broad one,
  `rizzdb_txn::handover::=rizzdb_index::attach::` scoped to `handover.rs` (88 resolved paths:
  its imports of the attach's three items are otherwise reported as naming items its scope had
  in `handover`; nothing else in `handover.rs` resolves to a name `attach` holds, and the MIR
  is equal). `Move-Allow-Pub:` the eight modules and the install step's seven re-exported
  items.
- **Follow-ups after I3 (not moves).** `ebd48e7`: `8ca98ed`'s line goes, `roaring` a
  dev-dependency again (one move too early: I4 needed it, `da9197a`). `e48b7b3`, test-only:
  one decode fixture, `rizzdb_index::testing::fixture` (`testing`-gated, documented), used by
  the decode tests and the engine half, so `the_decode_fixture_is_the_engines_index_state`
  pins the very fixture again; `rizzdb-txn`'s tests no longer name `roaring`; `count-lines.sh`
  lists the new test and support files (it had failed since I3 on the moved
  `index_file_tests.rs`). `544e5a5`: what was `pub` only for the I2–I3 interval is
  `pub(crate)` (`ValueCodes::limit`, the fields of `LoadedIndex` and `LoadedPosition` with
  gated accessors for `rizzdb-txn`'s file checks, `insert_bit`, `remove_bit`, `persist::decide`,
  `file::write_index_file_buffered`, `PMap::node_bytes`, `PBitmap::chunk_count`); the
  `#[allow(unused_imports)]` and `dead_code` allowances of the interval go. `35ab671`: stale
  comments (review of item 6, F5).
- **Preparation for I4.** `58731b7`: `FacetPlan::indexes()` (review of item 3, note 7),
  `BitmapScan::as_request` `pub`; `pub` and docs on the ordered core; the algebra's `Txn` links
  code spans; the algebra imports from defining modules (two code paths through imports);
  `txn.rs` imports `ordered_of_table` on its own line. `da9197a`: `use roaring as _;` again (the
  I4 candidate was NOT EQUAL on 12 bodies, `facet_counts`, `bitmap_scan`, `facet_candidates`
  in all four configurations, every changed line the `roaring` printing).
- **I4 (`9ba3834`).** `facets` (the request types and B13's algebra; the two `impl Txn` blocks
  stay in `facets.rs`) and `ordered` (`IndexDelta` … `IndexKeep`; `ordered_of_table`, the
  transaction's ordered reads and the gated read probe stay in `ordered.rs`). ADR amendments
  in this commit: 0024, 0029, 0030, 0032. Resolved-path rewrites of the two split modules
  scoped to the moved and the staying files (`rizzdb_txn::facets::`, `rizzdb_txn::ordered::` in
  `facets.rs`, `ordered.rs`, `lib.rs`). `bffc2b2`: the line goes; `rizzdb-txn` no longer
  depends on `roaring`.
- **Verdicts** (the `check-mir` runs on `git commit-tree` objects whose trees equal the
  commits').

  | Commit | `check-move.py` | `check-mir.sh --no-mir-inline` | inlined release |
  | --- | --- | --- | --- |
  | `fa46e98` (in-crate) | MOVE | EQUAL as built (12 175 items, 1 x 4; 250 s) | (as built) |
  | `6455a08` (in-crate) | MOVE | EQUAL as built (12 212 items, 1 x 4; 151 s) | (as built) |
  | `a93268a` (I3) | MOVE (.rs only; 9 other files) | EQUAL (13 549 items, 2 x 4; 205 s, 4.8 GB removed) | 6, explained below |
  | `9ba3834` (I4) | MOVE (.rs only; 4 other files) | EQUAL (13 565 items, 2 x 4; 208 s, 5.0 GB removed) | 2, explained below |

  Candidates that failed, kept in the session scratch directory `scratchpad/29c-7/`
  (`I3-check-mir-c1.txt` 12 differences, `-c2` 6, `-c3` 2; `I4-check-mir-c1.txt` 12; with
  their patches and candidate revisions).
- **The inlined-release differences, explained** (from a release-only run with `--keep`, each
  body compared statement by statement with locals, blocks and allocations renumbered, the moved
  modules' paths mapped, `let`, `debug`, `scope` and storage lines left out):
  - I3, `IndexWriter::new::{closure#0}`: the same 14 statements and the one call
    (`ValueCodes::new`); one 16-byte allocation dump of identical bytes (an empty `BTreeMap`
    root) instead of two: the class of items 5 and 6.
  - I3, `LoadedIndexWriter::from_file`: the same calls (`read_index_file`, `file_name`,
    `from_loaded`); before, as a cross-crate caller of `rizzdb_index::file`, it inlined the
    derived `IndexFileHeader::clone` (field copies and `Vec<PositionHeader>::clone`) and the
    `map_err` closure (a direct `corrupted` call); now both are calls inside the crate: I2's
    difference reversed.
  - I3, `Engine::create`: `Recovered::default()` (derived, now another crate's) is inlined (a
    `RepStates::default` call, an empty `Vec` and `BTreeMap`; two more allocation dumps of
    their constants), a call before.
  - I3, `EngineInner::from_parts`: `SyncReps::new` and `take_retired` (moved, small) are
    inlined, calls before; with them the inliner also inlines same-crate callees it called
    before, all unchanged (`Table::note_mutation`, `CatalogSnapshot::default`,
    `CommitTimes::default`, `RetentionCounters::default`, `CloseState::default`,
    `AnatomyStats::default`, `EngineConfig::test_inject_rep_panic`, `DurabilityLeader::new`);
    the other 46 calls are the same, the moved ones by their new path.
  - I3, `EngineReplay::open` and `recovery::open`: the derived `DerivedReport::default` (now
    another crate's) inlined, a call before; in `EngineReplay::open` also a closure
    (`{closure#7}`, with `TableId::eq` and `IndexDef::is_ordered`) inlined; the other calls the
    same, `rizzdb_index::recovery::{load, end_replay, finish_report}` by their new paths.
  - I4, `facet_counts`: the same 602 statements and 43 calls; one allocation dump of identical
    bytes fewer.
  - I4, `Txn::prepare`: the derived `WriteIndexes::default` (now another crate's) inlined, a
    call before; two more allocation dumps (its empty vectors).
  The inliner's rule is not confirmed (no rust-src with the pinned toolchain, as before).
- **Criterion 6.** `cargo test -p rizzdb-index` runs 34 tests: the 20 decode-rule tests
  (`file_tests::`: X1–X11, every truncation and bit flip, the crafted files, the large file)
  and the 14 unit tests of `pmap`, `pbitmap`, `persist` (13 in the ci profile, which leaves
  out `pmap::tests::grows_and_drains`).
- **The loom command.** `RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo
  test -p rizzdb-txn -p rizzdb-lsm -p rizzdb-index --release --lib loom_`: 43 tests (4 in
  `rizzdb-index`, 3 in `rizzdb-lsm`, 36 in `rizzdb-txn`), warning-free, after I3, after I4 and at
  the end.
- **Criterion 3.** The residue (`count-lines.sh`'s production count per file): `index/maintain.rs`
  279 (cap 320), `index/read.rs` 412 (450), `facets.rs` 201 (230), `ordered.rs` **302 (290,
  12 over)**, `handover.rs` 226 (260); 1 420 of the 1 550 in all; `build.rs` 585 (uncapped).
  `ordered.rs` is over its cap because it keeps, besides `ordered_of_table` and the
  transaction's ordered reads, the `testing`-gated index read probe (`set_index_read_probe`,
  `run_index_read_probe`, about 20 lines), which the cap did not count; reported, not changed.
  The `grep` for `install_prune`, `apply_mutation`, `settle*`, `keeps_of` and `select_batch`
  in `rizzdb-txn`'s production files finds `index/maintain.rs` only (`select_batch`,
  `keeps_of`, `install_step`).
- **Criterion 5.** `git diff 79c9479 HEAD -- crates/rizzdb-query crates/rizzdb-bench` is empty.
- **Lines** (`count-lines.sh`). `rizzdb-index`: 4 885 production, 314 support, 1 875 test lines
  (2 069 / 0 / 548 at `f8eb521`); `rizzdb-txn`: 16 032 production (18 789). Moved by item 7:
  about 2 800 production lines (spec estimate 2 150; the facet algebra and the writer were
  larger than estimated), plus the 314 support lines (the test writer and the decode fixture).
- **Tests** (ci profile, per crate): `rizzdb-index` 33 (13 before), `rizzdb-txn` 611 (631
  before; the 20 decode tests moved); total 1 368 unchanged, 57 skipped, after every commit.
- **Latency report (criterion 9).** The "after" binary: `9933c0f`, built the same way
  (`cargo build --release -p rizzdb-bench --bin rizzdb-experiment`, no features, `testing: off`;
  sha256 `e54e1796…c436249a`), copied to `scratchpad/29c-after/`; the "before" binary of item 1
  (`79c9479`, sha256 `57e24175…f1db563f`, unchanged). The protocol of item 1, both binaries back
  to back, five interleaved rounds (each round: before's three commands, then after's), the
  same commands and extraction (`run.sh`'s commands in `run2.sh`, `summarize.py`). Run twice
  (A and B); the host's load average was 1.4–3.1 during both (no other process running; below
  1 at item 1), so the "before" figures are also higher than item 1's. Median (min–max), µs or
  ns per mutation:

  | Figure | A before | A after | B before | B after |
  | --- | --- | --- | --- | --- |
  | commit-disk A W=1 `commit()` p50 | 177.7 (160.3–182.4) | 188.7 (158.4–212.7) | 202.4 (174.5–228.1) | 204.8 (176.9–263.5) |
  | commit-disk A W=1 `commit()` p99 | 627.2 (566.9–675.2) | 612.9 (485.7–907.0) | 591.2 (521.0–625.5) | 774.7 (514.9–1 049.3) |
  | commit-disk A W=1 section hold mean | 5.6 (5.1–6.1) | 6.5 (4.8–6.7) | 6.4 (5.3–7.6) | 6.9 (5.1–9.5) |
  | commit-disk A W=16 `commit()` p50 | 876.9 (848.3–922.3) | 932.2 (832.6–1 075.7) | 906.1 (868.8–1 035.8) | 987.8 (852.1–1 046.8) |
  | commit-disk A W=16 `commit()` p99 | 2 518.3 (2 183.7–2 745.9) | 2 491.1 (2 306.9–2 768.3) | 2 421.2 (2 211.7–3 847.3) | 2 466.7 (2 110.3–2 829.8) |
  | commit-disk A W=16 section hold mean | 18.9 (17.1–20.9) | 20.0 (16.8–22.0) | 18.0 (17.9–20.8) | 21.2 (17.2–21.8) |
  | commit-disk B (paced) `commit()` p50 | 458.3 (433.3–468.3) | 452.3 (417.3–489.4) | 460.8 (444.1–530.8) | 494.6 (421.3–512.7) |
  | latency reference, single-row `commit()` p50 | 38.0 (33.1–44.9) | 42.9 (38.2–52.8) | 38.0 (33.1–44.5) | 41.9 (39.7–44.1) |
  | latency reference, single-row `commit()` p99 | 100.0 (77.5–109.5) | 130.6 (100.0–139.4) | 95.2 (79.9–124.5) | 97.6 (78.3–105.2) |
  | latency reference, `Commit` hold mean | 13.9 (12.0–16.3) | 15.7 (14.4–20.6) | 14.7 (12.5–23.5) | 15.3 (14.2–19.4) |
  | latency reference, sync apply (ns per mutation) | 6 720.6 (6 121.2–8 019.8) | 7 242.4 (6 967.6–10 592.4) | 6 743.2 (6 219.6–6 973.5) | 7 101.3 (6 867.1–7 772.4) |
  | latency lsm+index, single-row `commit()` p50 | 44.3 (40.7–50.8) | 43.6 (42.0–62.3) | 47.5 (42.4–58.5) | 44.2 (42.2–51.4) |
  | latency lsm+index, single-row `commit()` p99 | 116.8 (103.9–123.2) | 114.7 (95.2–151.8) | 109.2 (82.5–176.8) | 114.6 (86.6–139.2) |
  | latency lsm+index, `Commit` hold mean | 16.3 (15.0–21.2) | 17.4 (16.4–19.7) | 17.7 (16.3–19.7) | 17.4 (15.6–20.8) |
  | latency lsm+index, sync apply (ns per mutation) | 6 606.2 (6 098.4–7 659.4) | 7 180.0 (6 076.7–7 980.3) | 6 912.1 (6 384.7–7 429.8) | 7 021.6 (6 786.0–9 349.0) |

  **Reading.** No median differs by more than the runs' own spread (max − min) in both runs;
  in one run (B) the W=16 section hold mean differs by 3.2 against the before runs' spread of
  2.9 (the after runs' is 4.6), in A by 1.1 against 3.8: read as noise. Consistent in both
  runs and within the spread: the reference storage's single-row `commit()` p50 (+13 %, +10 %)
  and its sync apply per mutation (+8 %, +5 %); the LSM figures move both ways. **Not
  investigated by changing code:** the spec's step is "the `#[inline]` list", and adding
  `#[inline]` is performance work outside B17's list that needs a decision (review of item 6,
  N2). Where to look first, if the coordinator wants it: since I3 the writer's per-row calls
  into `codes`, `root` and `shared` are local again; on the commit path the engine now calls
  across the boundary, per record, `SyncReps::apply` (non-generic, not `#[inline]`) and,
  through it, the writer's apply by dynamic dispatch as before; the read paths' per-row
  functions of N2 (`LatestValues::{get, set}`, `ValueCodes::{code_of, intern, value}`,
  `IndexShared::{code_of, row_code}`, `insert_bit`, `remove_bit`, `PBitmap::{insert, remove}`)
  are now called only inside `rizzdb-index` (a `grep` of `rizzdb-txn`). Raw outputs: `scratchpad/29c-after/runs`,
  `runs2`.
- **Review of item 6, folded in** (the table is in the review log): F1 `8da9065`, F2
  `adacf76` (and the I3/I4 amendments in the move commits), F3 `62d574f`, F4 and N1 `544e5a5`,
  F5 `35ab671`, N4 `9933c0f`; F6 in the spec's item 6 row.
- **Deviations, to be confirmed by the coordinator.**
  1. `put_row` and `bump` moved to `rizzdb_index::writer` (`pub`; the spec does not list them;
     the writer calls them, the engine keeps `put_row`'s path through `authority`).
  2. `sync_tests.rs` is a crate-root test module with the modules `synchronous` and
     `handover`, not a child of `handover.rs`; the engine tests' names change.
  3. B18's open decision: the decode fixture is one `testing`-gated module of the index crate
     (`rizzdb_index::testing::fixture`), reached through a copy for one commit range
     (`bd3f1d8`..`e48b7b3`).
  4. `IndexWriter::install_prune` (called by staying tests) is a `testing`-gated `pub` wrapper,
     not production `pub(crate)` as the spec's B17 note lists.
  5. Preparation commits the spec does not name: `8ca98ed`, `da9197a` (row 123's pattern, the
     other direction) and `6455a08`, `bb59d19`, `40ac2b9` (the nested-body path mapping of
     `check-mir`; the last two change test support code without behaviour change: a local for
     two panic messages, `QUIET_ONCE` beside `INJECTED_PANIC` in `sync_rep.rs`).
  6. Rewrites of resolved paths scoped to a whole staying file (`rizzdb_txn::authority::` in
     `authority.rs` at `fa46e98`, `rizzdb_txn::handover::` in `handover.rs` at I3,
     `rizzdb_txn::{facets, ordered}::` in `facets.rs`, `ordered.rs`, `lib.rs` at I4), each
     reported by `check-move.py` and covered by an EQUAL `check-mir`.
  7. `write_index_file_buffered` and `insert_bit` are `pub(crate)` (the spec's lists make the
     first production `pub` and the second the gated bit mutator; no caller outside the crate
     remains, review of item 6, F4); `position_mut` stays `pub` as listed.
  8. `ordered.rs` is 12 lines over its cap (criterion 3, above).
  9. The latency runs' host load (above); the protocol itself was run unchanged.
  10. F3 of the review of item 6 as unit checks on literal MIR lines, not fixtures (the log of
      `62d574f` says why).
- **Noticed, not changed.** `tests::wait_until_covered_times_out_on_sim_clock` (`lib_tests.rs`)
  hung once for 24 minutes in a ci run under load (30 reruns pass in 0.03 s); probably: if the waiter
  thread starts only after the test's 20 ms sleep and its clock advance, its deadline is taken
  from the advanced clock and nothing advances it again; `docs/suggestions.md`.
- **Item 7 status: `Implemented`.** Commits `bd3f1d8`, `fa46e98`, `dd50537`, `8ca98ed`,
  `6455a08`, `bb59d19`, `40ac2b9` (I3 preparation), `a93268a` (I3), `ebd48e7`, `e48b7b3`,
  `544e5a5`, `35ab671` (after I3), `58731b7`, `da9197a` (I4 preparation), `9ba3834` (I4),
  `bffc2b2`, `9933c0f` (closing), `8da9065`, `adacf76`, `62d574f` (review of item 6) and this
  log's commit; local only. Before each code commit the per-push checks (ci profile 1 368
  passed, 57 skipped; the one hang above, rerun); after I3, after I4 and at the end also both
  documentation builds, `scripts/check-bench-plain.sh` (11 commands, `testing: off`), `cargo
  check -p rizzdb-index --all-targets` (no warning) and the loom command. Not run: the full
  checks of the done gate (the batch's own: the full nextest, the release differentials, the
  tiny and column configurations, the crash campaign).

### Item 8 (`EngineInner` grouping, seven commits), 2026-11-29

- **Commits**, one per group, in the spec's order (smallest blast radius first); each changes
  only the struct (and the new group struct beside it in `lib.rs`), its constructor in
  `open.rs` and field paths (`self.x` -> `self.group.x`). The paths were rewritten from the
  compiler's own errors (E0609 "no field", E0615 "method, not a field"), only at the reported
  span, repeated until the workspace built in every target; a group whose name equals one of
  its fields (`builds`, `tasks`, `commit`) was first built under a temporary name, then
  renamed. No method moved, no logic changed.

  | Commit | Group | Fields (declaration order) | Files |
  | --- | --- | --- | --- |
  | `606f771` | `hooks: Hooks` (`testing`) | `checkpoint_hook`, `checkpoint_step_probe`, `index_read_probe`, `build_hook`, `create_index_hook`, `backup_hook`, `capture_probe` | 7 |
  | `719da1b` | `builds: IndexBuilds` | `builds`, `build_failures` | 3 |
  | `ddd2b54` | `tasks: Tasks` | `executor`, `weak`, `tasks`, `background`, `storage_tasks`, `_clock_wake` | 6 |
  | `93a195e` | `checkpoint: Checkpoints` | `checkpoint_run`, `manifest`, `checkpoint_wal_mark`, `capture_steps` (`testing`) | 10 |
  | `aec000b` | `snapshots: Snapshots` | `conflict_horizon`, `version_horizon`, `registry`, `gc`, `retention`, `next_txn_id` | 11 |
  | `7d989ff` | `reps: Representations` | `maintenance`, `indexes`, `index_stats`, `sync_stats` | 13 |
  | `01929ae` | `commit: CommitPipeline` | `anatomy`, `commit_times`, `maintenance_waiting`, `priority_gate`, `section` (was `commit`), `visible_ts`, `assigned_ts`, `durable_ts`, `lowest_pending_sync`, `wal_spare`, `leader`, `wal_appended` | 13 |

- **Final shape (criterion 7).** `EngineInner` in declaration (= drop) order: `config`,
  `tasks`, `reps`, `commit`, `checkpoint`, `vfs`, `hooks` (`testing`), `poisoned`,
  `snapshots`, `catalog`, `locks`, `recovery`, `lsm_env`, `builds`, `close`, `dir_lock`: 9
  top-level fields (`config`, `vfs`, `poisoned`, `catalog`, `locks`, `recovery`, `lsm_env`,
  `close`, `dir_lock`) and 7 groups, 6 without `testing`; `dir_lock` last. 50 fields before
  (48 in the spec's count plus the two probes, deviation 1).
- **Criterion 8.** `grep -rn as_any_mut crates/` is empty (B8, item 2);
  `SyncWriter::index_writer` is the provided method.
- **Checks.** Before each commit: `cargo fmt --all --check`, both clippy runs,
  `scripts/check-disallowed.sh`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`,
  the loom build (`RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test
  -p rizzdb-txn -p rizzdb-lsm -p rizzdb-index --release --lib --no-run`, warning-free) and
  `cargo nextest run --workspace --profile ci`: 1 368 passed, 57 skipped, after every commit.
  After the last: `cargo doc --workspace --no-deps --all-features` (`-D warnings`),
  `scripts/check-bench-plain.sh` (11 commands, `testing: off`), the loom command (43 tests:
  4 + 3 + 36, warning-free), `cargo check --all-targets` of each crate alone (no warning).
  Not run: the full checks of the done gate.
- **`check-mir.sh REV` (as built), per commit.** A field-path change is expected to differ;
  the verdict is evidence here, not a gate. The tool prints at most 30 diff lines per body, so
  it was run through a wrapper (`scratchpad/29c-8/mirfull.py`) that replaces the module's
  `difflib` to record both whole bodies of each difference as the tool normalised them and
  otherwise calls `check_mir.main` unchanged; `classify2.py` then strips every projection
  through the new group type (`(X.N: rizzdb_txn::G)` -> `X`), masks field indices (the
  projected field's type stays printed) and renumbers locals and blocks. A body equal after
  that differs only by the regrouped fields' projections and the numbering they shift.

  | Commit | Verdict | Bodies | Projections only | Other (all reviewed) |
  | --- | --- | --- | --- | --- |
  | `606f771` | NOT EQUAL (278) | 277 + the new struct | 273 | `Engine::start`, `from_parts` in `test`, `testing` (`dev`, `release` EQUAL: the group is gated) |
  | `719da1b` | NOT EQUAL (169) | 168 + the new struct | 160 | `Engine::start`, `from_parts` in the 4 configurations |
  | `ddd2b54` | NOT EQUAL (677) | 676 + the new struct | 668 | the same 8 |
  | `93a195e` | NOT EQUAL (510) | 509 + the new struct | 501 | the same 8 |
  | `aec000b` | NOT EQUAL (386) | 385 + the new struct | 377 | the same 8 |
  | `7d989ff` | NOT EQUAL (641) | 640 + the new struct | 632 | the same 8 |
  | `01929ae` | NOT EQUAL (538) | 537 + the new struct | 528 | the same 8, and one test (below) |

  The other bodies, statement by statement (locals and blocks erased, as multisets):
  - `from_parts`: the `EngineInner { … }` aggregate lists the group instead of its fields; one
    new aggregate of the group; the cleanup drops of the moved temporaries on unwind paths
    change with the evaluation order (one `drop` of the group temporary more, or fewer drops of
    single fields), and in one configuration a `StorageLive`/`StorageDead` pair of the
    temporary. The constructor, as the spec allows.
  - `Engine::start`: its cleanup path drops the partially moved `EngineInner` field by field
    (`inner.dir_lock` is assigned before `Arc::new_cyclic`); the group's per-field drops
    become one drop of the group, and the flag switches between them go. This chain is the
    compiler's printed drop order of the top-level fields, read out per commit
    (`scratchpad/29c-8/dropord.py`), e.g. at `01929ae` (`testing`): `config tasks reps commit
    checkpoint vfs hooks snapshots catalog locks recovery lsm_env builds dir_lock` (fields
    without drop glue are not dropped), in each commit equal to the declaration order.
  - `01929ae`, test `tests::read_only_transactions_reject_writes_and_skip_the_commit_mutex`:
    the text of `assert!(e.commit.is_poisoned())`'s panic message, which `assert!` builds from
    the source expression, is now `e.commit.section.is_poisoned()`.

  Nothing else differs. Scratch removed after each run (3.6 GB each).
- **Drop order.** Field declaration order is drop order; `Engine::drop` (close, `stop_tasks`,
  `seal_on_close`) runs before any field drops and only its paths changed. Each group sits at
  its first field's position and keeps its members' relative order; top-level fields keep
  theirs; `dir_lock` stays last. What moves earlier, per commit (from the source, every pair
  whose relative order changed), and why it cannot be observed. Every `Drop` impl of the
  workspace was listed and those reachable from the fields read: `SimFile` (and a real file's
  descriptor), `SimLock`/`StdLock` (only `dir_lock`), `RunHandle` (inside `catalog` and
  `lsm_env`, which keep their order), `FileHold`, `SnapshotPin`, `ThreadExecutor` (the
  executor stays second); none reads another field of `EngineInner`, and none is in a moved
  field except as noted.
  - `606f771`: the four later hooks drop before `poisoned` … `build_failures` (and
    `capture_probe` before `wal_appended`, `checkpoint_wal_mark`, `capture_steps`). They hold
    closures the tests installed (`Arc<dyn Fn>`); no `Drop` impl of a field calls a hook, and a
    closure dropped earlier only releases its captures earlier, when nothing else of the
    engine is alive.
  - `719da1b`: no pair changes order.
  - `ddd2b54`: `background` (an atomic), `storage_tasks` and `_clock_wake` drop before every
    field between `executor` and their old positions. Both task maps are `None` once
    `Engine::drop`'s `stop_tasks` ran (every `Engine` holds a strong reference, so this
    precedes the last one's drop), and before `Engine::start` they are empty; `TaskHandle` has
    no `Drop`. `_clock_wake` is an `Arc<dyn Fn>` that bumps `lsm_env`'s progress counter
    through its own `Arc`; the clock holds only a `Weak` (`on_advance`), so a clock move during
    or after the drop skips it either way. `tasks` still drops before `storage_tasks`.
  - `93a195e`: only `checkpoint_wal_mark` and `capture_steps` (atomics, no drop glue) move.
  - `aec000b`: `registry` (and `gc`, `retention`, `next_txn_id`, no drop glue) drops before
    `catalog` and `locks`. `SnapshotRegistry` has no `Drop`; every `SnapshotPin` owns its own
    `Arc<SnapshotRegistry>`, so the engine's reference going first never frees the registry
    under a pin; the registry's `Arc<LockStats>` is its own clone.
  - `7d989ff`: no pair changes order (the four fields were already adjacent).
  - `01929ae`: the timestamps (atomics), `wal_spare` and `leader` drop before `checkpoint`,
    `vfs`, `hooks`, `poisoned`; `wal_appended` also before `snapshots` … `builds`. `leader`'s
    `SyncPoint` holds the current WAL segment's sync handle and the WAL's shared state,
    `SpareMaker` a `vfs` clone and the shared state; neither type nor `WalShared` has a `Drop`.
    They still drop after `section` (whose `Durable` holds the same segment), in the same
    order as before, so the segment's last handle is released by the same field. A file
    handle's drop concerns that file only (`SimFile`: the handle count and the freeing of a
    deleted file's data, under the sim's own state through its own `Arc`; a real file: its
    descriptor), independent of when the checkpointer's files or the `vfs` field drop.
    `wal_appended` is an `Arc<AtomicU64>` shared with `lsm_env`, without drop glue beyond the
    count.
  No field's position mattered, so none stayed at the top level beyond the spec's nine.
- **Deviations, to be confirmed by the coordinator.**
  1. `Hooks` has seven fields, not five: `checkpoint_step_probe` (`dd1b570`) and
     `index_read_probe` (`d360a0f`), both added on 2026-11-27 after the spec, are
     `testing`-gated test probes of the same kind and are grouped with the hooks, so the
     top-level count stays the spec's nine.
  2. The group structs are private items of the crate root (visible crate-wide, like the
     fields were); each member keeps its visibility, and a group field is `pub(crate)` where a
     member was.
  3. The constructor evaluates each group's initialisers where the group stands, so a few
     side-effect-free initialisers run in another order (e.g. `SnapshotRegistry::with_locks`
     now before `RootCell::new` of the catalog); visible only in the unwind cleanups of
     `from_parts` (above).
  4. One assertion message of a test changed with its expression (above).
  5. `check-mir` was run through a wrapper that records whole bodies (the tool unchanged), and
     the differences were classified by two scripts in the session scratch directory
     (`scratchpad/29c-8/`: `mirfull.py`, `classify2.py`, `dropord.py`, and the per-commit
     outputs `mirN/out.txt`, `mirN/classify.txt`).
- **Item 8 status: `Implemented`.** Commits `606f771`, `719da1b`, `ddd2b54`, `93a195e`,
  `aec000b`, `7d989ff`, `01929ae` and this log's commit; local only.

## Review log

Review of ADR-0041 and the spec, round 1 (fresh agent, 2026-11-26): the ADR "not acceptable
as drafted", the spec "not approvable"; 2 blocking, 10 major, 10 minor. The reviewer found no
hidden engine dependency in the moving files and confirmed as logic-free B1, B3, B5, B6, B11
and B13 as described, the GAT shape of `RowSource`, the four movable loom models, the
43-test count and that `rizzdb-base → rizzdb-log` creates no cycle.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 1, 1 (blocking) | Items 1–4 would start while ADR-0041 is `Proposed` | Fixed: the ADR is accepted before item 1 |
| spec | round 1, 2 (blocking) | Items 3, 5 and 7 below the process's review level (facet reads implement snapshot equivalence; the index file reader and loading; the commit-section flag) | Fixed: `ultra` for items 1–7 |
| spec | round 1, 3 (major) | B9's engine-wide hook map could deadlock (hooks commit and reach other indexes' prunes) and its new test was vacuous (index ids are never reused) | Fixed: the hook stays in `IndexShared` as a closure that upgrades the engine's weak reference; B9 is logic-free |
| spec | round 1, 4 (major) | Pins that do not exercise the changed path (B7 through `LogBuild`; B5 through a model's copy; B15 has no negative test) | Fixed: engine-path pins named; a new build test; a negative test first for B15 |
| spec | round 1, 5–6 (major) | The testing export surface was about half of what staying tests and loom models touch; `not(loom)` helpers would start compiling under loom | Fixed: the list is in the spec; gates keep `not(loom)`; the loom command must be warning-free after I2 and I3 |
| ADR, spec | round 1, 7 (major) | "Glue = every engine `impl` block" cannot fail, and left the prune install (the same shape as `try_attach`) and its failure semantics in the engine, with a hand-written copy in the loom models | Fixed: ADR decision 4 is a closed list; new cut B8 `install_step` in the index crate, called by the engine's pass and the loom models; the residue is capped per block |
| ADR | round 1, 8 (major) | Invariants that crate privacy enforced become convention across three crates | Fixed: ADR decision 7 and a dependency lint (`cargo tree`) |
| ADR, spec | round 1, 9 (major) | Missing amendments: 0019, 0022, 0024, 0029, 0030 | Fixed: listed in the ADR's header; each made in the commit that moves the code |
| spec | round 1, 10 (major) | The grouping left drop order to the implementer (`dir_lock` must stay last) | Fixed: the rule is in the spec; each field that moves earlier is justified in the log |
| ADR, spec | round 1, 11 (major) | Line figures disagreed between the ADR, the items and the cut rules; the line-count criterion waved through | Fixed: reconciled (5 200 moved, about +700 added); the expected total against the baseline is stated before item 1 and the user is told if it is above |
| ADR, spec | round 1, 12 (major) | "Tested without the engine" overstated: every decode-rule test of the index file stays in the engine | Fixed: cut B18 makes those tests engine-free and they move with the reader; criterion 6 |
| ADR | round 1, 13–14 (minor) | Dependencies understated; the foundation still carries engine concepts; missing alternatives (a generic `Subscription<T>`; the wrapper guard's real weakness) | Fixed: stated; both alternatives added with their reasons |
| spec | round 1, 15–18 (minor) | B1's "mirror" undefined; B13's lazy reader, counter order and return value; `RowChunk`; what "the ordered core" is | Fixed: each specified |
| spec | round 1, 19–22 (minor) | The `#[inline]` list; the latency comparison on a loaded host; closing chores; an "unchanged orders" list | Fixed: list extended; both binaries run back to back at the close; chores listed; the section added |

Review of ADR-0041 and the spec, round 2 (a second fresh agent, 2026-11-26): both
"acceptable with listed fixes"; no blocking design gap; 8 major, 9 minor. All applied; no
third round. The reviewer re-checked against the code and found closed: B1, B5, B6, B7, B9,
B15, B18, the re-export list, the field count and the moved-line totals.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 2, 1 (major) | I2 could not compile alone: `persist` names `IndexRoot` and the index file, and the framework trait names `RepRoot` and (after B8) `IndexWriter`, all of which moved in I3 | Fixed: I2 moves the data that names no writer (`rep`, `root`, `codes`, `shared`, `file`, `persist`); I3 moves the framework and the writers together |
| spec | round 2, 2 (major) | B8's signature and order under-specified: two statistics objects; `keeps` by value would free retained values under the commit mutex; the retired list must go back into the set on every path; the error path's exact order | Fixed: the signature borrows `keeps` and takes the framework's statistics; the pass keeps its own counters; a "B8" section states the order and the invariants |
| spec | round 2, 3 (major) | The loom models hold a writer, not a `SyncReps`, and could not call the step; a fifth model in `loom_read_guard` | Fixed: the models' rewiring is specified (a set with the writer, commits through `SyncReps::apply`, retired roots dropped after unlock); `for_tests` and `load` compile under loom; the fifth model is a pin |
| ADR, spec | round 2, 4 (major) | `index_writer` is a method of a public trait, used by the engine's gated test support too; a module doc says the framework never names index types | Fixed: a `#[doc(hidden)]` provided method; the doc is rewritten and ADR-0016 and ADR-0035 amended in B8's commit |
| spec | round 2, 5 (major) | `index/check.rs`, the engine's `Indexes` map and the `PruneHook` alias were on no list | Fixed: `check` moves in I3; `Indexes` and the alias go to `index/maintain.rs`; 29b's `pub(super)` fields return to private in B16 |
| ADR, spec | round 2, 6 (major) | The "closed list" omitted call sites (checkpoint capture, the commit path's ordered writes, accessors, the adapter, test support); per-file caps left other files uncounted; two caps were tight | Fixed: the ADR lists the call-site class; criterion 3 adds a `grep` over the index crate's logic entry points; caps raised to 1 550 in all |
| ADR | round 2, 7 (major) | Re-exported types carry their now-public methods to the crates above; the lint was unspecified | Fixed: `#[doc(hidden)]`, a second lint rule, the residual stated in decision 7; the lint defined on `cargo metadata` edges |
| spec | round 2, 8 (major) | Four loom models would stop running between their move and the closing commit | Fixed: the loom command changes in the commit that moves them |
| spec | round 2, 9–11 (minor) | Drop order: more fields move earlier than listed; misplaced and missing testing items; the hook's failed upgrade | Fixed: "including but not limited to" with the WAL and registry fields named; the list corrected; `expect` |
| ADR, spec | round 2, 12–14 (minor) | ADR-0032 cites line numbers and its algebra moves; amendments belong to the cut where the cut is the change; the commit guard's drop order omitted the anatomy recorder; a wrong decision number; two figures for added lines | Fixed |
| spec | round 2, 15–17 (minor) | "Tells the user" is weaker than the stop rule; B13's lazy reader parameter; single-item batches | Fixed: "stops and asks"; the parameter type; the deviation and its reason stated |

Review of item 1 (`ultra`, an independent agent, 2026-11-28, range `79c9479..3bb2325`): no
blocking or major finding. Mutants the review killed with the existing tests: the rollover
reset made a no-op, no reset around the cross-check, no reset on the panic path,
`set_rollover` made a no-op, three `after_image`/apply variants, `PoisonOnUnwind` storing
`false`. Items 2, 3, 7 and 8 are contract corrections accepted here, to be confirmed by the
coordinator's decision-log row 117.

| Finding | Severity | Disposition | Fixing commit |
| --- | --- | --- | --- |
| 1. The two B1 tests pin "at least one of the two rollover resets runs": removing the reset in `locks::enter` alone, or in `SectionGuard::drop` alone, passed everything | Minor (tests) | Fixed: `locks::tests::entering_the_commit_section_resets_the_rollover_state` (armed outside a section, idle on entry) and `leaving_the_commit_section_resets_the_rollover_state` (armed inside, idle after the drop, before any new entry). Verified by temporary mutation: without the reset in `enter` the first fails and the second passes; without the reset in `drop` the second fails and the first passes (source restored each time). **Accepted:** the mutant "reset before the flag restore inside `drop`" is unobservable (both are thread-locals of the dropping thread and nothing runs between the two statements); only the pair's presence is pinned, the order is checked by diff | `28b58bf` |
| 2. `rizzdb_txn::locks::WaitHistogram` is a new public path (B2) | Note (contract) | Accepted: the type becomes public in `rizzdb-base` anyway (row 117) | none |
| 3. `Rollover`, `rollover()`, `set_rollover()` are `pub(crate)`, not `pub` as B1's text says | Note (contract) | Accepted: `pub` until the foundation move would add them to `rizzdb-txn`'s public API; they become `pub` with the section functions at the move (row 117) | none |
| 4. B2's temporary re-exports (`pub(crate) use crate::cell::RootCell` in `root.rs`, `pub(crate) use crate::PoisonOnUnwind` in `synchronous.rs`, the private `use crate::stream::publish_to` in `lib.rs`) and move artifacts | Minor (tidy) | Fixed, no behaviour change: callers name `crate::cell::RootCell`, `crate::PoisonOnUnwind` and `crate::stream::publish_to` (`ddl.rs`, `lib.rs`, `open.rs`, `catalog.rs`, `lsm/publish.rs`, the handover loom model); the three re-exports are gone. `repr.rs`'s `pub use crate::root::RepId` stays (public path). Also: the duplicate `AtomicU64 as StdAtomicU64` import and the `crate::locks::` self-paths in `locks.rs`, and `use crate::stream;` in `stream.rs`, removed. Not a move commit. Loom command after it: 43 (3 + 40), warning-free | `b3d24d3` |
| 6. `publish_to` drops disconnected and cancelled subscriptions, but a mutant that retains every subscription passed the whole fast tier (pre-existing) | Note (tests) | Fixed before `publish_to` changes crate: `stream::tests::publish_drops_cancelled_and_full_subscriptions` (a cancelled subscription dropped at the first publish, a full one at the second, the live ones kept in order). Verified by temporary mutation (`retain` returning `true` for every subscription): the test fails; restored | `a51cf95` |
| 7. Two B3 mutants survive (`image.or(put_row(m))` for `put_row(m).or(image)`; `put_row(m)` alone in `replay_position`) | Note | Accepted, no action: probably equivalent (row 117) | none |
| 8. `repr.rs` now holds only the `RepId` re-export | Note | Left for item 5 or 6 (row 117) | none |

Checks before each fix commit: `cargo fmt --all --check`, both clippy runs, `check-disallowed.sh`,
`cargo doc -D warnings`, the ci profile (1 346 passed after F1, 1 347 after F6 and after F4;
57 skipped each time); after F4 the loom command.

Review of item 2 (`ultra`, an independent agent, 2026-11-28, range `3bb2325..9c6701b`): no
blocking or major finding; five minor gaps in the pins, each fixed by a test that was checked
against the named mutant by a temporary edit (source restored each time, confirmed by `git
diff`). The notes are contract corrections and observations accepted without a code change,
to be confirmed by the coordinator's decision-log row 118.

| Finding | Severity | Disposition | Fixing commit |
| --- | --- | --- | --- |
| 1. The loom models' commits go through `SyncReps::apply` (B8), whose `catch_unwind` turns a panic in the writer's apply into a disconnect; no check after the committer joins | Minor (tests) | Fixed: `Model::commit` and `commit_row` assert after the apply that `sync_stats.disconnects` is 0 and the lifecycle `Attached`. Mutant (a panic in `IndexWriter::apply_private` at commit 3, loom only): `loom_index_root_capture_is_atomic` fails at the new assertion. **Also seen:** without the new assertion the mutant fails the same model too (a schedule where the reader runs after the commit finds the index not covered), so the exhaustive schedule search already caught this mutant; the assertion names the cause. Loom command after it: 43 (3 + 40), warning-free | `1d27861` |
| 2. `install_step`'s Err arm: removing `sync.retire(rep)` survived | Minor (tests) | Fixed: `a_panic_in_a_prune_install_disconnects_the_index` asserts after the GC that the set holds no writer of the index, and after the next commit that the root is still empty and the index `Disconnected`. Mutant (no `retire`): fails at the first new assertion | `163e590` |
| 3. `install_step`'s Ok arm: "the step never drops a `Retired`" unpinned (`drop(retired)` for `sync.retired = retired` survived) | Minor (tests) | Fixed: `the_install_step_leaves_the_old_root_in_the_set`, a unit test of the step under the engine's commit section (the retired list empty before, not empty after an install that changed the root), with a testing-gated `Retired::is_empty`. Mutant (`drop(retired)`): fails | `163e590` |
| 4. The `Skipped` outcome never asserted | Minor (tests) | Fixed: `a_rebuild_before_the_install_skips_it` (the prune hook calls `request_rebuild`: `prunes_skipped` 1, no install counted, `between` never called, the hook called once, the index `Registered`, then rebuilt exact). Mutants: no `prunes_skipped` bump: **fails**; no epoch comparison: **passes, equivalent**: the step then finds no writer (the rebuild retired it), and a writer with another epoch can be in the set only after a handover attach, which runs under the index's maintenance mutex that every caller of the pass holds (`maintain_index`'s caller, `prune_indexes` by `try_lock`); a test could show the difference only by attaching from inside the hook without that mutex, a state the engine cannot reach | `163e590` |
| 5. Arguments checked only by reading: `usize::MAX` for `max` in the pass's `retained_values` (B5); `max_codes` and `work_batch` in `LoadOptions` (B11) | Minor (tests) | Fixed: (a) `the_keep_set_read_walks_at_most_work_batch_versions` (work batch 2, lock statistics on; two dirty rows of one batch each gain a newer version from the hook, so the read may examine only the first): no `Authority` hold above 2 items. Mutant `usize::MAX`: fails (4 versions in one hold). (b) `persisted_recovery::a_lower_code_limit_at_reopen_rebuilds_with_x6` (reopened with `max_index_codes` 10: `P`, 20 keys, rebuilt for "file check: … X6: position 0: 20 values above the code limit 10", `I` loaded). Mutant (`max_codes: u32::MAX - 1` in `load_options`): fails. (c) `recovery::tests::load_options_are_the_configurations` (the three accessors; work batch 0 gives 1). Mutants `work_batch: WORK_BOUND` and the missing `.max(1)`: fail. **Accepted residual:** a mutant of the use site, `end_replay` passing another chunk size than `opts.work_batch` to the settle, survives: the chunk size changes only the settle's path (points or one scan) and its chunk count, which neither the recovery report nor a counter shows, and the `Authority` hold maximum cannot tell (point reads hold one row; recovery's version pruning takes holds of exactly `work_batch`). A pin would need a new observable, a change the spec does not name | `a37b3e9` |
| 6. `install_step` takes `rows: &[(Timestamp, u64)]` (the spec's text says `&[u64]`) and is `pub(crate)` | Note (contract) | Accepted: the code is right (`install_prune` takes the batch's keys); `pub(crate)` until item 4 (B17) and the move (row 118) | none |
| 7. B5: `ids` is now freed after the guard on every arm, never inside the section | Note | Accepted (row 118) | none |
| 8. B7 reads `work_batch` once and drops the scan cursor a few statements earlier | Note | Accepted: `work_batch` is a function of an immutable configuration (logged under B7); the cursor is dropped after its last use (row 118) | none |
| 9. `record_prune_install` (the step) now runs before the pass's local `pruned \|=` | Note | Accepted: a local, not observable (row 118) | none |
| 10. The stored prune hook holds a `Weak<EngineInner>` | Note | Accepted: no reference cycle; the upgrade's `expect` is B9's (row 118) | none |
| 11. The spec's B8 bullet on `IndexWriter::for_tests` belongs to B16 | Note | Accepted: `for_tests` is B16's testing surface (item 4); `new` and `load` are ungated (row 118) | none |
| 12. Two pre-existing surviving mutants: no per-position `prune_installs[p]` bump; a publish when nothing changed | Note (tests) | The first is pinned by 5 (a), which asserts `prune_installs[0]` is 1 (mutant checked: fails). The second (optional in the review) is left without a pin (row 118) | `a37b3e9` (first) |
| 13. Loom schedule counts before and after B8 | Note | Recorded: identical, 50, 55, 55, 1 457 and 165 for the five models | none |

Checks: the three commits' tests are test-only and independent; `cargo fmt --all --check`, both
clippy runs, `check-disallowed.sh`, `cargo doc -D warnings` and the ci profile (1 353 passed,
57 skipped; 1 348 before) ran on the tree holding all three, before the first of them was
committed; the loom command after the model edit: 43 (3 + 40), warning-free.

Review of item 3 (`ultra`, an independent agent, 2026-11-28, at `e02ef21`): no blocking or
major finding. **The reviewer's verification:** an old-versus-new trace harness over the B13
reads gave 268 lines byte-identical before and after in debug (default, column and tiny
configurations) and release (default and column); the pin matrix passed (142 tests in debug,
141 in release, in each of the three configurations); 25 mutants were killed; the loom command
43. Each fix below is a test checked against its named mutant by a temporary edit (source
restored, confirmed by `git diff`); each fix commit was checked on its own (`cargo fmt --all
--check`, both clippy runs, `check-disallowed.sh`, `cargo doc -D warnings`, the ci profile:
1 355, 1 361 and 1 362 passed, 57 skipped each time). Notes 5–8 are accepted without a code
change, to be confirmed by the coordinator's decision-log row 120.

| Finding | Severity | Disposition | Fixing commit |
| --- | --- | --- | --- |
| 1. `tests/read_errors.rs` calls none of the B13 entry points; "a failed read counts nothing" (`count_index_scan` after the fetch) unpinned | Minor (tests) | Fixed: `read_errors::failed_facet_reads_count_no_index_scan` (the draft of a lost session, checked and kept): `facet_counts_filtered` (failing recheck), `bitmap_scan` with a failing recheck and with a failing fetch from the store, `facet_candidates` (failing read) each return the injected error, one failing read each, and `index_scans`, `candidates`, `rechecked`, `false_positives` stay unchanged; without the fault each answers and counts one scan. Mutants, all killed at "a failed read counts no index scan": the scan counting before the fetch; the candidates counting before their read; the counts and the scan counting before propagating the algebra's error | `5c5fd61` |
| 2. `ScanRows::{committed, rechecked, passed}` → `count_index_scan`, and the counts' `count_index_scan(0, rows_fetched, 0)`, asserted by no test | Minor (tests) | Fixed: `facets::index_scans_count_candidates_rechecks_and_false_positives` (every storage): a scan with three committed candidates, two dirty ones rechecked, one of them failing, counts `[1, 3, 2, 1]` (scans, candidates, rechecked, false positives) and returns the right rows; the counts without a condition `[1, 0, 2, 0]`, `rows_fetched` 2; the candidates `[1, 6, 0, 0]`. Mutants, all killed: `passed` never incremented; `committed` from the exact set; `rechecked + 1`; the counts reporting 0 rechecked | `9821145` |
| 3. `the_freshness_check_reports_a_flipped_bit` reaches only the image branch of `compare_with_fresh` | Minor (tests) | Fixed: `index::tests::the_freshness_check_reports_a_bit_count_that_differs` (a counted re-insert of a set bit: the image unchanged, asserted; only the writer's count differs; the error names both counts). Mutant (no counter comparison): killed (the check returns `Ok`). **Left unpinned:** the position-count branch (a writer and a fresh build of one definition cannot differ in positions without a second mutator) and the engine's recheck of `visible_ts` after taking the section (a race; pre-existing) | `94e96d7` |
| 4. The debug assertions B13 moved (`FacetPlan::debug_assert_fetches_conditions`, `of_estimate`) and the `+ own` of the estimates' rows untested | Note (tests) | Fixed: three debug-only `should_panic` tests (`candidates_without_a_condition_column_panic_in_debug_builds`, `a_bitmap_estimate_of_an_invalid_scan_panics_in_debug_builds`, `a_candidates_estimate_of_an_invalid_request_panics_in_debug_builds`); the test of 2 asserts both estimates with a write set of three rows. Mutants, all killed: each assertion removed; either estimate's rows without the own rows | `9821145` |
| 5. The scan filters the own rows before the fetch | Note | Accepted: unobservable (a pure step, no read, lock, counter or error between; row 120) | none |
| 6. B10's field compiles in every `testing` build (the bench's `verify` too) | Note | Accepted: as the spec says (row 120) | none |
| 7. (Forward) `FacetPlan.indexes` is a private field the `Txn` glue reads, which needs an accessor at I4; `check.rs` holds the engine half and `compare_with_fresh`, which I3 must split | Note | Accepted, for item 7 (row 120) | none |
| 8. `facet_plan_only` black-boxes `(TableDef, FacetPlan)` | Note | Accepted: the same work as before (row 120) | none |

Review of items 4–5 (`ultra`, an independent agent, 2026-11-28, range `6c904b4..186dce6`):
no blocking finding, two major. The reviewer confirmed the moves pure (`check-move.py` MOVE,
an own diff), ADR-0041 decision 6 held, the loom switch consistent across the crates,
`c242ddd` sound (four extra cases stayed NOT EQUAL), and B16, B17 and B18 as specified (32
tests → 20 decode + 13 engine). **The reviewer did not re-run `check-mir.sh` on `ba829e8`
and `472a290`** (not enough disk); the verdicts above are the implementer's. Each new test
or lint rule below was checked against its mutant or evasion by a temporary edit (source
restored, confirmed by `git diff`). Fixes 1, 3–5 and 12 are one script commit; the notes
accepted without a change are to be confirmed by the coordinator's decision-log row 121.

| Finding | Severity | Disposition | Fixing commit |
| --- | --- | --- | --- |
| 1. Rule (b) of the dependency lint flagged the generic hidden methods only as a path through the literal type name; `sub.push(r)`, `stats.lock(m, c)`, aliases, `Self::`, split lines, macros, block comments, char literals and `r#cancel` passed | Major (lint) | Fixed: `scripts/check_foundation_names.py hidden` (comments and string, byte, raw-string and char literals blanked first; paths may span lines). `rizzdb-query` and `rizzdb-bench` may not name `Subscription`, `Published`, `LockStats`, `WaitHistogram`, `Timed` or `subscribe_at_current` (checked first: neither crate names any of them; `lock_stats()` and `LockStatsSnapshot` are other names, so nothing legitimate breaks), nor call `cancel`, `with_locks`, `without_patches`, `queued_mutations`, `lock_ranked`, `lock_std`, `record_wait` on any receiver. A generic method needs a value of a named type, which the engine's API hands out only through those names. Fixture 16/16 (an alias, a type alias, a parameter type, `subscribe_at_current`, a raw identifier on a continued line, a block comment inside the path, a macro's input, a char literal holding a quote, a split path; the non-code cases not flagged). Planted evasions, each flagged: a `Subscription` parameter with `s.push(r)` in `rizzdb-query`; `l.lock_std(..)` on an alias and `commit_waits.record_wait(d)` in `rizzdb-bench`; `use rizzdb_txn::locks::{LockStats as L}` | `09d2acf` |
| 2. ADR-0019 lacked the dated amendment ADR-0041's header and the spec require in the commit that moved the code (`472a290`) | Major (process) | Fixed: the amendment, saying it follows `472a290`. **The other amendments ADR-0041's header lists, for the commits made so far:** 0016 and 0035 (B8, `c54438a`), 0024 (B6, late, `e8a4037`) and now 0019 exist. **Still due:** 0022 at I2 (the persistence decisions and the index file) and I3 (load, replay and settle); 0024 at I3 (`RetainedValues`, `RetainedBatch` change crate with `keep`) and I4 (`IndexDelta`); 0031 at I3 (its citations of `index.rs` lines become symbols as the writer moves); 0029, 0030 and 0032 at I4 (the ordered core, `IndexDelta`, the facet algebra) | `ed722e2` |
| 3. `WaitHistogram::record` became `pub` without `#[doc(hidden)]` and was not in the lint: `rizzdb_txn::WaitHistogram::record` was a new public method (criterion 5), reachable through `SyncStats`' and `LsmStats`' public fields | Minor | Fixed: `#[doc(hidden)]` and renamed `record_wait` (a name no other method of the workspace has), forbidden by rule (b) on any receiver; four callers follow | `c9c7338`, `09d2acf` |
| 4. Rule (a): (i) only path dependencies were edges; (ii) manifests outside the members unseen; (iii) only edges *to* the two crates checked | Minor (lint) | Fixed: (i) edges by name (registry and git edges, shown by feeding them to the rule); (ii) a `Cargo.toml` under the root outside the members (not `target/`, `.git/`, `refs/`) naming either crate fails the run (planted: flagged); (iii) allow-lists of the outgoing edges: `rizzdb-base` → `rizzdb-core`, `rizzdb-log`, `loom` (verified against `cargo metadata`); `rizzdb-index` → those, `rizzdb-base`, `roaring`, `crc32c`, dev `rizzdb-seed`, `proptest`, `rand`, `rand_chacha`, so not `rizzdb-lsm` (criterion 2). Fixture 13/13; the old fixture line `rizzdb-index -> rizzdb-txn` is now flagged too | `09d2acf` |
| 5. Nothing pinned "`rizzdb_txn::locks` re-exports exactly the six items" | Minor (lint) | Fixed: `check_foundation_names.py reexports` (every `pub use` of `rizzdb_base::locks`, directly or in a brace group, in `rizzdb-txn/src` must be the six of `locks.rs` or the root's `WaitHistogram`; the first must exist). Planted `pub use rizzdb_base::locks::enter_commit_section;` in `locks.rs` and `pub use rizzdb_base::{locks::in_commit_section};` in `lib.rs`: both flagged. **Limit:** a re-export through a renamed crate path is not followed | `09d2acf` |
| 7. 13 `pub` fields of the structs B17 made `pub` in `loaded.rs` have no doc comment (would fail `missing_docs` inside I3's pure move) | Minor | Fixed in place: documented | `8a76169` |
| 8. `IndexWriter::{load, replay_exact, settle_loaded}` and `insert_bit` unconditionally `pub`; the spec puts them behind `testing` | Minor | Fixed in place for the three methods: their production callers are all in `writer.rs`, so the bodies are private `*_inner` functions and the three names are `testing`-gated `pub` wrappers (`load` without `not(loom)`, for the loom models, as `for_tests`). **`insert_bit` stays production `pub` for now:** from I2 to I3 the writer (still in `rizzdb-txn`) calls it in the index crate's `root`; at I3, with the writer beside it, it narrows to the crate with a gated `pub` for the staying tests (item 7) | `8a76169` |
| 9. `rizzdb-base` had no unit test of `ranked`, `assert_not_held`, `in_commit_section`, `enter_cross_check`, the guard's restore | Minor (tests) | Fixed: five engine-free tests (the flag through nested guards; ranks rising, equal ranks at the gate, the authority and the leaves, a freed rank; a lower and an equal rank panicking; `assert_not_held` panicking; debug only where the check is). Nine mutants killed by `cargo test -p rizzdb-base --lib` | `51c83d7` |
| 10. The mutant "`reports_work` always true" survives everything (older) | Note (tests) | Fixed: `holds_report_work_only_outside_the_section` (work 5 outside, 0 inside the section and inside the cross-check); the mutant fails it | `51c83d7` |
| 11. CI's single-crate loop lacks `rizzdb-base` | Note | Fixed | `eec1c8b` |
| 12. ADR-0041 decision 2 says `cargo tree`; the script uses `cargo metadata` | Note | Fixed: a dated amendment to ADR-0041 (with the rules as built: names forbidden, outgoing allow-lists, the re-export pin) | `09d2acf` |
| 13. B16's gated mutation surface is wider than `insert_stray_bit` | Note | Confirmed and completed here: the gated mutators are `IndexWriter::insert_stray_bit`, `IndexWriter::set_install_panic`, the `IndexShared::prune_hook` field, `LoadedIndexWriter::{set_code_limit, apply_replay}`, and (finding 8) `IndexWriter::{load, replay_exact, settle_loaded}`; the gated read accessors are `LatestValues::page_bound`, `PruneCursor::in_row`, `IndexWriter::positions` and the six `PositionState` getters (`codes`, `latest`, `dirty_since`, `dirty_values`, `bits`, `expected_bits`), `IndexShared::test_row_code`, and the images and checks listed under B16 | none |

Checks before each code commit: `cargo fmt --all --check`, both clippy runs,
`check-disallowed.sh`, `cargo doc -D warnings`, the ci profile (1 362 passed after `c9c7338`
and `8a76169`, 1 368 after `51c83d7`; 57 skipped each time); `scripts/check-scripts.sh`
after the script commit (shellcheck run). The first ci run of `51c83d7` failed one test
outside the change, `differential::representations_load_after_crash`, for one random seed
(`RIZZDB_SEED=11835445646767657356`); it fails the same at `4a93d69` (before this session),
so it is pre-existing (`docs/suggestions.md`); the rerun passed.

Gate over items 1–5 (2026-11-29, local checks only, commit `4a93d69`): every step of the full
checks passed. Default, `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column`: 1 410/1 410 each (1
skipped); differentials in release 114/114; loom 43 (3 + 40); doctests, both doc builds,
release clippy, `check-bench-plain.sh`, `check-scripts.sh`; single-crate checks of
`rizzdb-log`, `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-model` (the gate script did not yet check
`rizzdb-base` alone: the next gate does, row 121); crash campaign seeds 3700–3749, 300/300.
The review fixes of items 3–5 and items 6–8 are covered by the next gate (seed base 3800).

Decisions after item 6's first attempt (row 122): `check-mir` takes a nested closure's path
(`8e5dd87`); the decode tests move with I3 and criterion 6 is checked at item 7;
`representations_load_after_crash` resolves the category index by name (it failed for
`RIZZDB_SEED=11835445646767657356`, before and after this phase's commits).

Review of item 6 (`ultra`, an independent agent, 2026-11-29, at `f8eb521`): no blocking or
major finding; six minor findings and four notes, each folded into item 7 as a non-move
commit. **The reviewer's verification, summarised:** `check-move.py` MOVE and `check-mir.sh
--no-mir-inline --inlined-release-report` EQUAL on its own runs of `1f56176` and `5c2536f`
(13 497 items each; the 2 and 3 inlined-release differences re-explained from untruncated
bodies); as-built `check-mir` on every non-move code commit (EQUAL except the test-only
`c85ce84` and `aaa4e69`, whose differences are the ones their messages name, and `5bb7632`,
N3); the engine's public API not widened (the diff of `rizzdb-query` and `rizzdb-bench` empty,
the generated docs); every planted dependency edge, hidden name and hidden call flagged by
`check-disallowed.sh`; the test lists equal by name (14 tests to `rizzdb-index`, 33 renamed);
the full nextest, the loom command (43) and both documentation builds pass. Not run by the
reviewer: the tiny and column configurations, the release differentials, the crash campaign.
To be confirmed by the coordinator's decision-log row 124.

| Finding | Severity | Disposition | Fixing commit |
| --- | --- | --- | --- |
| F1. The slot rule of `check-disallowed.sh` did not scan `crates/rizzdb-index/src` since I2 (a planted `&row.values()[0]` in `shared.rs` passed) | Minor (lint) | Fixed before any further move: the fourth directory; the planted read is flagged (exit 1), reverted; `check-scripts.sh` passes | `8da9065` |
| F2. I2 moved code of ADR-0016 (`rep`) and ADR-0022 (`file`, `persist`) without the dated amendments due in that commit | Minor (process) | Fixed: the two amendments, saying they follow `5c2536f`; the amendments of I3 and I4 are in the move commits (`check-move.py` reads docs files beside a move) | `adacf76`; `a93268a`, `9ba3834` |
| F3. The negative self-test `nested_closure_of_other_crate_changed` differs by callee path, so it does not test the nested-closure rule | Minor (tool test) | Fixed without changing the rule: three unit checks on literal MIR lines (a fixture cannot print another crate's closure offline, nor a non-closure segment after `{closure#N}`): a workspace crate's nested path erased, another crate's and one with a non-closure segment kept; each fails against its mutant of the rule | `62d574f` |
| F4. `persist::decide` and `file::write_index_file_buffered` `pub` but used only inside the crate; also `PMap::node_bytes`, `PBitmap::chunk_count` | Minor | Fixed: all four `pub(crate)`; a doc link of `decide_capture` to `decide` a code span | `544e5a5` |
| F5. Stale comments: `repr.rs` ("defined in `root.rs`"), `pbitmap.rs` (`index_file::…`), `rep.rs` (a doc on a private `use`) | Minor (docs) | Fixed, with the same kind in `sync_rep.rs`, `recovery.rs` and the engine's index-file tests | `35ab671` |
| F6. `8e5dd87` and `f8eb521` lack the `Work-Item` trailer; the spec's item 6 row omits `bfd85ea`, `48b76fe`, `8e5dd87`, `f8eb521` | Minor (process) | History not rewritten: the four commits are in the spec's row; the two missing trailers are noted here; item 7's commits carry `Work-Item: phase-29c/7` | this log's commit |
| N1. `ValueCodes::limit` and the `pub` fields of `LoadedIndex`, `LoadedPosition` are interim surface | Note | Fixed at I3's follow-up: `pub(crate)`, with `testing`-gated read accessors for `rizzdb-txn`'s file checks (the spec's "through accessors") | `544e5a5` |
| N2. Non-generic per-row functions across the crate boundary without `#[inline]` | Note | Reported with the latency figures (item 7's notes); no `#[inline]` added (performance work, a decision) | none |
| N3. An as-built `check-mir` run on `5bb7632` reports 31 differing bodies (6 dev, 14 release, 11 testing), not the trial's 23; all only the three `roaring` paths | Note | Recorded here | none |
| N4. Doc links to `IndexWriter` and `LoadedIndexWriter` were made code spans for I2 | Note | Restored where the target is public (`codes.rs`, `file.rs`); spans kept for the crate-private `tables_bytes`, `VALUE_PAGE` and the gated `write_index_file` | `9933c0f` |

Follow-ups of item 7 (2026-11-29, coordinator; rows 124, 125).

*Latency investigation.* The reference storage's `commit()` p50 after the moves was above the
"before" binary in every run (A +13 %, B +10 %, then C +11 %, D +2 %), apply per mutation
+8, +5, +2, +2 %: each inside its run's spread, the direction the same four times. Per the
spec the `#[inline]` list was tried: a third binary ("trial", `239e303` with `#[inline]` on
`LatestValues::{get, set}`, `ValueCodes::{code_of, intern, value}`,
`IndexShared::{code_of, row_code}`, `insert_bit`, `remove_bit`, `PBitmap::{insert, remove}`
and `SyncReps::apply`), the same protocol unchanged, before / after / trial interleaved, five
rounds, twice. Median (min–max):

| Figure | C before | C after | C trial | D before | D after | D trial |
| --- | --- | --- | --- | --- | --- | --- |
| commit-disk W=1 `commit()` p50 (µs) | 189.0 (183.2–217.6) | 189.2 (162.1–227.1) | 186.9 (169.0–209.0) | 186.3 (173.0–193.0) | 184.7 (176.2–201.3) | 187.3 (139.8–200.5) |
| commit-disk W=1 section hold mean (µs) | 6.0 (5.9–8.6) | 6.4 (5.3–9.1) | 7.5 (5.2–10.5) | 5.8 (4.9–6.0) | 5.8 (5.7–6.1) | 6.5 (4.9–6.9) |
| commit-disk W=16 section hold mean (µs) | 18.0 (17.6–20.2) | 19.0 (18.0–20.0) | 17.8 (16.8–20.0) | 18.8 (17.2–19.6) | 18.3 (18.1–19.0) | 18.8 (17.5–21.1) |
| reference `commit()` p50 (µs) | 46.4 (40.3–51.8) | 51.6 (47.2–55.4) | 39.8 (38.4–44.3) | 50.5 (42.5–57.3) | 51.5 (45.7–55.9) | 50.5 (43.9–53.5) |
| reference sync apply (ns/mutation) | 7 388 (6 688–7 673) | 7 519 (7 321–8 244) | 7 353 (6 669–7 657) | 7 488 (6 669–8 491) | 7 670 (7 249–8 217) | 7 532 (7 413–8 172) |
| LSM `commit()` p50 (µs) | 49.0 (42.8–52.4) | 49.9 (42.5–53.0) | 45.3 (39.4–61.9) | 57.2 (45.6–60.6) | 49.7 (44.8–63.2) | 50.3 (42.2–59.9) |

Reading: the trial is at or below "before" on the two figures that had moved (p50 −14 % and
0 %, apply −0.5 % and +0.6 %). Not resolved: the trial's W=1 section hold is 0.7–1.5 µs above
the other two in both runs, with overlapping ranges; which attribute matters was not
separated. The host's load average was 1.5–3.5 with nothing else running, so none of these
figures is a measurement to quote: P3 has no performance gate and the close measurement runs
on its own host. The attributes are committed (`2c2dde7`, row 125) as an extension of B17's
list. Binaries: before `79c9479` (sha256 `57e24175…`), after `9933c0f`, trial sha256
`7166a67f…`; raw outputs were in the session's scratch directory (`29c-after/`, `29c-7/`).

*A test that hung.* `tests::wait_until_covered_times_out_on_sim_clock` hung once for 24
minutes inside a ci run. The waiter takes its deadline (`now + 3600 s`) from the sim clock
when its thread starts; the test advanced the clock once after 20 ms of real time, so a waiter
scheduled later than that computed its deadline from the advanced clock and nothing advanced
it again. Reproduced with a temporary 50 ms sleep at the waiter's start (killed after 60 s);
not reproduced by 50 672 plain runs under load. A defect of the test, identical at `79c9479`;
the engine's wait is bounded by its timeout on its clock. Fixed in `34c1448` (advance until
the waiter returns; 5 of 5 with the delay). Noticed and not changed: with a background
executor the wait spins with `yield_now` for the whole timeout (CPU, not liveness).

*`ordered.rs` over its cap.* The `testing`-gated read probe (20 counted lines) moved to
`ordered/probe.rs` (`e517764`: `check-move.py` MOVE with `run_index_read_probe` `pub(super)`,
`check-mir.sh` EQUAL as built, 10 382 items). `ordered.rs` counts 283 of 290; the five capped
files 1 401 of 1 550. `count-lines.sh` still counts the probe file as production.


Review of item 7 (`ultra`, an independent agent, 2026-11-29, range `f8eb521..c8e4668`): no
blocking or major finding; seven minor findings and five notes, each fixed by its own
non-move commit (local, `Work-Item: phase-29c/7`), to be confirmed by the coordinator's
decision-log row 126. **The reviewer's verification, summarised:** `check-move.py` MOVE on
`fa46e98`, `6455a08`, `e517764`, `a93268a` (I3, 9 other files read) and `9ba3834` (I4, 4);
`check-mir.sh` EQUAL as built on the three in-crate splits and with `--no-mir-inline` on I3
(13 549 items) and I4 (13 565), with the 6 and 2 inlined-release differences judged; as-built
`check-mir` on every non-move code commit, each difference where its message says (test
builds, the `roaring` printing, the rename of `install_prune_inner`, the new accessors); the
diff of `rizzdb-query` and `rizzdb-bench` since `79c9479` empty; the engine's public items
compared by rustdoc item lists (F1); every `pub` item of `rizzdb-index` narrowed to a fixpoint
in three builds (F2); planted dependency edges flagged; the test lists equal by name (37 tests
renamed, none gone); the full nextest (1 424 passed), the loom command (43) and both
documentation builds pass. Not run by the reviewer: the tiny and column configurations, the
release differentials, the crash campaign.

| Finding | Severity | Disposition | Fixing commit |
| --- | --- | --- | --- |
| F1. The engine's public API gained `rizzdb_txn::SyncStats::record_prune_install` (`pub` since `dd50537`) and `rizzdb_txn::BitmapScan::as_request` (`pub` since `58731b7`), against ADR-0041 decisions 7 and 8 | Minor (API) | Fixed: `record_prune_install` is `pub(crate)` (its one caller is in the crate); `as_request` is `#[doc(hidden)]` and one of the distinctive hidden methods `check_foundation_names.py hidden` forbids `rizzdb-query` and `rizzdb-bench` to call, with a fixture case (17/17 flagged) | `58b2cb1` |
| F2. 56 `pub` items of `rizzdb-index` are used by nothing outside the crate in any build; a second group is production `pub` that only tests use from outside; the spec's two lists say otherwise | Minor (visibility) | Fixed: the 29 items of the first list outside the container API of `PMap`, `PBitmap`, `Candidates` (27 items, which stay `pub`) are `pub(crate)` (28 in `27359d8`, `record_prune_install` in `58b2cb1`), re-derived at HEAD by compiling the engine's library, `--workspace --all-targets` and the loom library tests, all warning-free. Of the second group, six get a `testing`-gated `pub` wrapper over a `pub(crate)` `_inner` function (`install_prune`'s pattern): `IndexWriter::apply_mutation`, `SyncReps::get_mut`, `LoadedIndexWriter::settle`, `file::read_index_file`, `IndexRoot::empty`, `PositionRoot::heap_bytes`. **What stays production `pub` and why** (a correction of the spec's "Features and tests" lists, to be confirmed by row 126): `LoadedIndexWriter::from_loaded` and `from_file` (the recovery path calls them inside the crate; the spec listed them as gated, which they cannot be as production code; a gated wrapper was not added, per the coordinator); the types `IndexFileHeader`, `PositionHeader`, `IndexFileExpect`, `LoadedIndex`, `LoadedPosition`, `SettlePath`, `Settled` (they appear in the signatures of `pub` items: a type in a public signature must be `pub`); `ROW_CHECK_VALUES` (a constant the staying tests read; gating it needs a second name); the fields `IndexRoot::lower` and `PositionRoot::dirty_by_ts` (fields of `pub` data types whose other fields the engine's reads use; gating one field means an accessor and edited test sites, not a mechanical change). The spec's statement that `position_mut`, `read_index_file`, `FIXED_LEN`, `READ_SLICE`, `SettlePath` and `Settled` are production `pub` "because the engine's glue calls them" no longer holds after I3: the first is `pub(crate)`, the second gated, the next two `pub(crate)`, the last two `pub` only as signature types | `27359d8`, `58b2cb1` |
| F3. No check keeps a test hook of `rizzdb-index` behind the `testing` feature (a planted ungated block passed every check) | Minor (lint) | Fixed: `scripts/check_index_gates.py` in `check-disallowed.sh`: an item of `crates/rizzdb-index/src` whose doc starts `**Test support**` or `**Test only**` has a `cfg` requiring the feature on itself or an enclosing block (fixture 6/6; every gated documented item and block of the crate given the marker first). Plant: the gate of the `impl IndexWriter` block of `for_tests` removed: exit 1, the block named; reverted. `check-scripts.sh` passes | `3242bfe` |
| F4. The cap of `ordered.rs` is met only by the child file `ordered/probe.rs`, counted as production | Minor (criterion 3) | Fixed: `ordered/probe.rs` (wholly `testing`-gated) is in `count-lines.sh`'s `support_files`, the header says a file split out later with only gated code is listed in its commit, and the module doc drops the cap note. Counts at HEAD (item 8's field paths added a line to each): `ordered.rs` 284 of 290; 306 with the probe (22, now support); at `e517764` 283 and 303 | `831610a` |
| F5. `34c1448` advanced the clock until the waiter returned, so the test passed for any finite timeout | Minor (test) | Fixed: at most two advances, each followed by a bounded real-time wait (5 s); otherwise the waiter is released and the test fails. Verified: plain 0.02 s; with a 50 ms waiter delay passes (5.6 s); with the engine's deadline made 1 000 times the timeout, fails in 11.4 s instead of hanging; both reverted. A deadline below about twice the timeout would still pass (two advances by design) | `97be2c8` |
| F6. ADR-0032's amendment of 2026-11-29 calls `Txn::facet_counts_filtered` the Context's `Txn::facet_counts` renamed | Minor (docs) | Fixed: a dated correction under it (the Context's `Txn::facet_counts` still exists in `txn.rs` and `index/read.rs`; decision 2's call and its two forms stay in `facets.rs`) | `7e78e95` |
| F7. The crate doc and the manifest's `description` of `rizzdb-index` list what I2 moved; `testing.rs` has no module doc | Minor (docs) | Fixed: both name every module and the engine's glue; `testing.rs` documents the test writer family and the decode fixture | `37de342` |
| F8. The hook's `Once` stayed in the framework's module after the move | Note | Fixed: back in `testing.rs` as a private static; the panic messages through a local stay (the same text) | `6f7f048` |
| F9. 21 `dead_code` allowances on items that are `pub` in a library | Note | Fixed: removed; two come back on the `heap_bytes` that F2 narrowed (only the crate's tests call them); every build warning-free, loom included | `20a631b` |
| F10. Two mutants of the nested-closure rule survive the unit checks (any segment a workspace crate; two closure levels) | Note | Fixed: check 1 has a three-level path, a fourth check a later segment named like a workspace crate; each mutant (one level, `{0,1}`, exactly two, any segment after, any segment a workspace crate) fails a check in memory; 52 self-test cases | `b34774e` |
| F11. `check-mir` cannot show that `install_prune_inner` is the old `install_prune` (a rename) | Note | No action: the textual diff shows it | none |
| F12. File-wide resolved-path rewrites on staying files would let a staying item re-bound to a same-named moved one pass `check-move.py` | Note | No action: the reviewer found no such pair; `check-mir` resolves callees independently; an item-level rewrite form for the tools is suggested in `docs/suggestions.md` | none |

Checks: before each code commit the per-push list (ci profile 1 368 passed, 57 skipped);
after the last: both documentation builds, `scripts/check-bench-plain.sh`, the loom command,
`cargo check -p rizzdb-index --all-targets` and `cargo test -p rizzdb-index`: both doc builds
pass, `check-bench-plain.sh` 11 commands (`testing: off`), loom 43 (4 + 3 + 36, warning-free),
no warning, 34 tests (the 20 decode tests among them).

Review of item 8 (`high`, an independent agent, 2026-11-29, range `c8e4668..7311a0e`): no
blocking or major finding; one minor, four notes. The reviewer normalised the group paths
away (`.<group>.<member>` to `.<member>`, `.commit.section` to `.commit`) in the sources of
every one of the seven commits and found, after `rustfmt`, only the struct definitions and
the one struct literal of `from_parts` different (22 other touched files byte-identical); wrote
out the old and new drop sequence of all 50 fields and read every `Drop` impl reachable from a
moved field; compared the initialisation order (every side effect of `from_parts` precedes
the struct literal, unchanged); confirmed the `testing` gates, criterion 8 (`as_any_mut`
gone) and that the group structs are private, without derive or impl. Run by the reviewer:
both clippy lines, `cargo check -p rizzdb-txn` with and without the feature, `cargo nextest
run -p rizzdb-txn --profile ci` (611 passed). Not run by the reviewer: the tools
(`check-move.py`, `check-mir.sh`), the full done-gate checks, any latency measurement.

| Finding | Severity | Disposition | Fixing commit |
| --- | --- | --- | --- |
| F1. The spec's grouping table lists five `Hooks` members and 48 fields; the code has seven and 50 | Minor (docs) | Fixed: a dated note under the spec's table; the placement is accepted (row 126; deviation 1 of the item's notes) | this commit |
| N1. `Tasks::_clock_wake` is the one moved field with an observer outside the engine (the clock holds a `Weak` to it); it now drops second instead of third from last | Note | No action: the item's drop-order notes (`ddd2b54`) name the clock's `Weak` and why a clock move during the drop skips the closure either way | none |
| N2. The WAL's spare segment and sync handle now close before the manifest log and the `vfs` field | Note | No action: covered by the notes for `01929ae` (a file handle's drop concerns that file only) | none |
| N3. Four hooks drop before `snapshots` … `builds`; a test closure whose captures have a `Drop` reading engine state would see another moment | Note | No action: no hook in the tree does this; `testing` builds only | none |
| N4. The commit path's atomics now share one sub-struct with the section mutex; cache-line sharing may differ | Note | Not measured: item 7's latency tables were taken at `2c2dde7`, before item 8. Recorded as not verified in row 126; P3 does no performance work, and the close measurement of Phase 30b runs on the final layout | none |

A stalled test found by the coordinator's checks of the fix round (2026-11-29; row 126 (d)).
`rizzdb-txn::differential async_and_sync_histories_recover_to_a_prefix` took 544 s in one run
of the ci profile (usually 5 s) on an idle host, and passed. Reproduced: 5 of 240 runs of the
test binary were still running after 60 s; in each the test thread stood in
`EngineInner::admit_storage` → `StorageProgress::wait_unchanged` with no other thread alive
(seeds 9609908163937462141, 1237476343360968228, 5760366496441641270,
12918286186428845558, 4680342422443492122; each reproduces alone). Cause: the device is
halted, the halt left `max_frozen` frozen memtables, the engine is not poisoned (nothing
reached the WAL after the halt), so every later commit helps, fails and waits the write-stall
timeout, 60 s by default, on the real clock; the engine waits storage I/O errors out by
design. Not a change of 29c: the first seed takes 540 s at `79c9479` too. Fixed in the test:
`halted_config()` (a 50 ms timeout, as `crash_config` since `b3158c0`) for this suite and for
`engine_recovers_after_crash_to_a_model_state`, which had the same setup; the five seeds pass
in 0.3 to 0.5 s.

## Phase close (2026-11-29, coordinator; row 127)

**Full checks on `32f44c6`** (one run in a separate worktree, `--no-fail-fast`, the commands
of `AGENTS.md` with `rizzdb-base` and `rizzdb-index` among the single-crate checks and
`-p rizzdb-index` in the loom command): format, both clippy runs, the lint script, the whole
suite (1 424 of 1 424, 1 skipped), doctest, the release differentials (114 of 114), release
clippy, loom (43: 4 + 3 + 36, warning-free), both documentation builds,
`check-bench-plain.sh`, the tiny-LSM run (1 424 of 1 424), the column-primary run (1 424 of
1 424), the six single-crate checks, the script lint (shellcheck run) and a crash campaign
(seeds 3800–3849, 300 of 300) passed. The host's load average was 0.5–4.3 during the run.

**Latency report on the final commit (criterion 9).** The tables above stop at `2c2dde7`,
before item 8 and the review fixes, so the protocol was run again, unchanged (`run2.sh`,
`summarize.py`; five interleaved rounds, smoke scales), with the "before" binary (`79c9479`,
sha256 `57e24175…`) and a binary of `32f44c6` built the same way (sha256 `62967af5…`), twice
(E and F), after the gate, with nothing else running (load average 0.4 at the start of E,
1.4–1.8 during the runs, which the measurement itself produces on 4 cores). Median
(min–max):

| Figure | E before | E final | F before | F final |
| --- | --- | --- | --- | --- |
| commit-disk A W=1 commit p50 (µs) | 194.4 (186.0–203.2) | 180.2 (178.4–203.4) | 195.0 (142.2–221.3) | 194.8 (179.1–211.6) |
| commit-disk A W=1 commit p99 (µs) | 652.3 (502.1–868.4) | 531.9 (509.2–567.4) | 635.4 (409.9–697.6) | 590.9 (550.5–627.5) |
| commit-disk A W=1 section mean (µs) | 5.4 (5.0–6.4) | 6.0 (5.6–7.1) | 6.0 (4.3–8.0) | 5.9 (5.6–7.0) |
| commit-disk A W=16 commit p50 (µs) | 948.0 (896.6–958.8) | 916.7 (819.9–956.0) | 914.4 (857.2–980.7) | 887.3 (841.0–965.0) |
| commit-disk A W=16 commit p99 (µs) | 2 395.4 (2 081.0–2 877.8) | 2 435.4 (2 121.6–2 689.3) | 2 265.1 (2 008.1–2 624.9) | 2 408.1 (2 082.0–3 000.6) |
| commit-disk A W=16 section mean (µs) | 19.2 (17.8–20.4) | 19.3 (17.4–20.1) | 18.0 (17.8–21.7) | 19.5 (16.9–20.8) |
| commit-disk B commit p50 (µs) | 460.8 (424.7–497.6) | 457.1 (440.5–491.9) | 417.8 (403.2–504.7) | 432.0 (413.9–475.8) |
| latency reference single-row commit p50 (µs) | 42.3 (36.0–47.5) | 41.0 (38.6–48.0) | 40.7 (34.0–44.5) | 41.0 (34.4–46.5) |
| latency reference single-row commit p99 (µs) | 103.5 (95.4–138.1) | 110.4 (100.0–121.3) | 104.0 (79.5–121.2) | 94.8 (77.8–125.0) |
| latency reference Commit hold mean (µs) | 14.6 (13.3–16.5) | 15.1 (14.5–16.1) | 14.9 (12.2–16.5) | 14.9 (12.2–16.0) |
| latency reference apply ns/mutation | 6 578.2 (6 286.2–7 632.0) | 7 571.2 (6 977.4–7 967.8) | 7 037.2 (5 862.9–7 596.6) | 7 347.2 (6 350.3–7 697.0) |
| latency lsm single-row commit p50 (µs) | 43.7 (40.0–51.6) | 49.7 (43.4–62.7) | 40.5 (38.7–58.1) | 43.8 (41.0–55.9) |
| latency lsm single-row commit p99 (µs) | 104.3 (83.1–133.8) | 124.5 (99.4–138.7) | 86.2 (79.1–139.1) | 118.2 (83.4–149.1) |
| latency lsm Commit hold mean (µs) | 16.8 (14.4–20.9) | 17.6 (16.7–18.7) | 15.1 (14.7–18.7) | 16.0 (15.2–19.2) |
| latency lsm apply ns/mutation | 6 699.2 (5 954.4–14 258.8) | 7 439.5 (7 390.9–7 520.5) | 6 386.8 (5 975.4–7 258.7) | 7 436.4 (6 415.6–8 825.7) |

Reading. No median differs by more than its run's spread. `commit()` on disk (W=1, W=16,
paced) and the reference storage's `commit()` p50 are at or below "before" (−7 % to +3 %;
the +10 to +13 % of runs A–C is gone with the `#[inline]` list of `2c2dde7`). Two figures
are above "before" in both runs, each inside the spread: the apply cost per mutation
(reference +15 % and +4 %; LSM with an index +11 % and +16 %; +2 to +8 % in runs A–D) and
the LSM table's single-row `commit()` p50 (+14 %, +8 %) and p99 (+19 %, +37 %). Eight runs
of five one-second rounds on a shared host cannot separate about 0.5 to 1 µs per mutation
from noise, but the direction of the apply figure is the same in seven of the eight. A
likely cause is calls that crossed a crate boundary with the moves and are no longer
inlined: the release profile has no LTO, so a non-generic function without `#[inline]` is
not inlined across crates, and the list of `2c2dde7` holds only the twelve functions tried.
Not investigated further: P3 has no performance gate and does no performance work, and the
close measurement of Phase 30b runs on its own host. Recorded as not resolved (row 127) and
in `docs/suggestions.md` for P4. Raw outputs were in the session's scratch directory
(`29c-final/`).

