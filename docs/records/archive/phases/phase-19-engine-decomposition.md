# Phase 19 — Engine decomposition and legacy removal

- **Status:** Done (2026-11-15; code review: 3 low findings, resolved below). Approved
  2026-11-14 by agent judgment after one agent review round with 9 findings, all resolved below; [P2 decision log](../p2-decision-log.md) row 9)
- **Plan section:** [`docs/p2-plan.md#phase-19--engine-decomposition-and-legacy-removal`](../p2-plan.md)
- **ADRs:** none new. Decision D2 (no compatibility) removes the P0 upgrade, which ADR-0018
  decided ("Upgrade and replay details", rule 11), and WAL format 1 (ADR-0002). ADR-0002, ADR-0012
  and 0018 get an amendment note.
- **Size:** M

## Goal and exit criteria

Make the engine smaller and easier to change before the commit-path and read-path rebuilds
(Phases 20 and 21). Behavior does not change.

1. **Legacy reading removed.** The engine and the log crate no longer *read*:
   - WAL format 1;
   - manifest v1;
   - P0 checkpoints (`.ckpt`).

   The P0 upgrade goes with them: `Checkpointer::upgrading`, the recovery `legacy` and
   `upgrade` plans, the re-persist trigger and `RecoveryReport::upgraded`. The dead
   `EngineConfig::pump_batch` goes too.

   Such a database is **refused, never deleted**:
   - `open` returns `Error::Unsupported`, naming the format (P0 checkpoint, manifest v1 or WAL
     format 1).
   - `create` on such a directory refuses it as it refuses any directory holding data, and
     removes no file.

   For this, `holds_data` keeps recognizing `.ckpt` files and format-1 WAL headers. A manifest
   whose format byte is 1 decodes to `Unsupported` with a P0-specific message. A format-2 WAL
   header whose format byte is corrupted to 1 stays `WalCorrupted` (the disguised-header rule).
   The manifest is checked first. Covered format-1 segments left in a database that was
   upgraded earlier are not read, as today.
2. **Kept:**
   - **Full-state `.tbl`,** as the persistence of the reference (and columnar test) authority:
     it is the test oracle, and the crash loop and differentials reopen it (P2 decision log
     row 7).
   - **`MirroredDurable` and the full-state writer path it uses** (`Checkpointer::write`,
     `write_with`, `write_from`, `write_from_with`, `StateSource`, `FullStateFiles`,
     `ComponentFileWriters`, `recover_full_state`). They move into `rizzdb-log`'s `testing`
     module (`#[doc(hidden)]`). They drive the log crate's own recovery tests (`crash.rs`
     loops, `recovery.rs`, `recovery_v2.rs`), which cover behaviors no engine test covers:
     `ManifestMissing`, replay gaps, the lease and cleanup cases, multi-cycle crashes with
     segment rollover (review finding 1). Only their format-1 and P0 cases are deleted.
   - **The legacy fixtures** `write_p0_checkpoint`, `write_manifest_v1` and the `wal_format`
     switch, which the refusal tests need.
   - **`SystemEntry.file` and `FullStateEntry.file` stay `Option`:** no manifest format change.

3. **`lib.rs` split.** `crates/rizzdb-txn/src/lib.rs` keeps the crate docs, module list and
   re-exports, `Engine`, `EngineInner` (struct and construction) and the commit-section types.
   Its non-test code ends at ≤ 1 200 lines (`lib.rs`'s tests move to `lib_tests.rs`, as
   `index_file_tests.rs` already does). The rest moves, unchanged, into modules by concern:

   | Module | Contents |
   | --- | --- |
   | `config.rs` | `EngineConfig`, `PinPolicy`, retention budget types, `TestHooks` |
   | `open.rs` | `from_parts`, `new_authority`, `open_authority`, `load_component_rows` |
   | `accessors.rs` | transaction entry (`begin*`, `read_at`), horizons, pins, `subscribe_at_current`, projection and index accessors, `use_up_file_id_lease`, `RepresentationBytes`, `EngineSource` |
   | `ddl.rs` | `create_table`, `create_projection`, `add/rename/drop_column`, `alter_table`, `create_index` |
   | `checkpoint_capture.rs` | `checkpoint*`, `capture_checkpoint`, `capture` module, `install_capture`, `write_and_install`, derived-file checks, `CaptureProbe`, `CheckpointHook` |
   | `maintenance.rs` | `maintain*`, task spawning, representation accessors, waits and rebuilds |
   | `retention.rs` | `gc`, `retention`, live and retained bytes, retention counters |
   | `lsm_control.rs` | the `lsm_*` control and test hooks |
   | `stats.rs` | `reset_maxima`, anatomy, lock and sync stats, row accessors for tests |

   The tests in `lib.rs` move with the code they test.
4. **Tuning separated from test hooks.** The test-only and fault-injection fields move from
   `EngineConfig` into `EngineConfig::test: TestHooks` (`#[doc(hidden)]`, `Default`):
   `columnar_tables`, `conflict_prune_batch`, `work_batch`, `break_uniqueness`,
   `inject_rep_panic`, `inject_authority_panic`, `max_index_codes`, `read_faults`,
   `load_representations`. `EngineConfig` keeps only tuning and storage choices.
   - **Defaults:** `TestHooks::default` is hand-written and keeps today's values (`WORK_BOUND`,
     `PRUNE_BATCH`, `u32::MAX - 1`, `load_representations = true`).
   - **Visibility:** `TestHooks` is `#[doc(hidden)] pub`, not
     `#[cfg(any(test, feature = "testing"))]` as the plan says. `rizzdb-bench` sets `work_batch`
     and `load_representations` for measurements, and a feature flag would complicate every
     consumer (decision log row 9).
5. **No behavior change.**
   - The full definition of done passes.
   - `cargo nextest list --workspace` before and after differs only by the deleted
     format-1/P0 tests and the new refusal tests, each listed in the implementation notes.
   - `rizzdb-experiment latency --seconds 30 --storage lsm`, three runs each at Phase 18's last
     commit and at Phase 19's, on the same machine: the median `commit()` p50 differs by
     ≤ 10 %.

## Scope

**In:** exits 1–5.

**Out:**
- **The catalog as an `Arc` snapshot** (plan item). It moves to Phase 21. There, `Authority` is
  split, and the authority map and `last_mutation` that share the `Store` lock with the
  catalog move too. Done here, the swap would be redone in Phase 21 (decision log row 8).
- **Any change to the commit path** (Phase 20).

## Design

### Removal order

1. **Move the test support.** `MirroredDurable` and the full-state writer path move to
   `rizzdb-log::testing`.
2. **Remove format 1.** In `codec.rs` and `wal.rs`:
   - a genuine format-1 header decodes to `Unsupported`;
   - the disguised-header rule (`wal.rs` `disguised_format_2`) is unchanged.

   Manifest v1 decoding becomes `Unsupported` (`AnyManifest` keeps only v2). Recovery planning
   loses `legacy`, `upgrade` and `synthesize`.
3. **Clean up the engine.** `recovery.rs` and `lib.rs` lose the `legacy` rows parameter, the
   upgrading lease bypass and the re-persist trigger.
4. **Tests.** Deleted:
   - the P0 upgrade tests in `rizzdb-txn` `tests/recovery_v2.rs`;
   - the upgrade cases in `rizzdb-log`;
   - the upgrade unit test in `wal.rs`.

   New refusal tests, using the kept fixtures: `open` and `create` on a P0 checkpoint, on a v1
   manifest and on a format-1 WAL. They return `Unsupported` or the data refusal, and leave
   every file in place.

   `tests/maintenance.rs:91` loses its `pump_batch` line (edited, not deleted).

### Split mechanics

- **Pure moves.** Each moved method stays an `impl EngineInner` (or `impl Engine`) block in its
  new module, with visibility widened only to `pub(crate)` where a module boundary needs it.
- **Commits.** One commit per module, so each diff is a move. They are checked with
  `git diff --color-moved=dimmed-zebra` in review.

### `TestHooks`

- **Fields:** each field keeps its current type.
- **`Default`:** written by hand, keeping today's defaults (exit 4).
- **Call sites:** every `EngineConfig { x: …, .. }` becomes
  `EngineConfig { test: TestHooks { x: …, ..TestHooks::default() }, .. }`. These are about 240
  sites in 43 files, the bench crate included, and the change is mechanical.

## Test plan

- **Definition of done.** The full DoD, including loom and `RIZZDB_LSM_TINY`.
- **New refusal test.** Format 1 and P0 inputs are refused with `Unsupported`.
- **Inventory.** The implementation notes list the deleted tests, each with the legacy feature
  it tested.
- **Performance check.** Exit 5's comparison, run on the same host before and after.

## Open questions

None.

## Work items

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Stop reading format 1, manifest v1 and P0; move `MirroredDurable` to test support | Exit 1, 2; refusal tests | — | Implemented | `f8677dd` |
| 2 | `TestHooks` | Exit 4 | — | Implemented | `79a93c4` |
| 3 | Split `lib.rs` | Exit 3 | 1, 2 | Implemented | `4e6601b..d51fd42` |
| 4 | Verification | Exit 5 | 3 | Implemented | the `Work-Item: phase-19/4` commit (notes below) |

## Implementation notes

### Item 1 (legacy reading removed)

1. **Detection.** `checkpoint::legacy_database` names the first P0 file of a directory, in
   this order: a CRC-valid format 1 manifest, a P0 checkpoint above timestamp 0, a WAL segment
   with a genuine format 1 header holding data. `recovery::plan` returns it as `Unsupported`
   when no valid manifest exists and `holds_data` is true (a format 1 manifest is already
   `Unsupported` from `newest_valid_manifest`, with the P0-specific message
   `MANIFEST_V1_UNSUPPORTED`). `bootstrap` checks it before the manifest, so `create` refuses
   a P0 directory with `DatabaseExists`. Messages name the file and the format ("manifest v1",
   "a P0 checkpoint", "WAL format 1").
2. **`holds_data` without decoding P0 frames** (conservative choice): a genuine format 1
   segment holds data if any byte after its 16-byte header is non-zero. Before, it needed a
   valid P0 frame; a torn P0 segment now counts as data too, so `create` refuses rather than
   removes it. An empty `checkpoint-0.ckpt` without a manifest stays a bootstrap leftover
   (removed by `create`, as before and as `bootstrap_removes_leftovers_but_not_data` checks).
3. **Format 1 segment in a format 2 database.** A format 1 segment that replay would read is
   refused in `plan` (while it sums the replay bytes, reading only the header), so the refusal
   happens before the pre-replay lease extension writes a manifest; the `WalReader` refuses it
   too. A format 1 segment after a format 2 one stays `WalCorrupted`, as does the disguised
   header (checked first). Covered segments are skipped unread, as before.
4. **Codec.** `decode_record` refuses every format 1 payload; `encode_record_as(_, FORMAT_1)`
   stays for the fixtures. The framing helpers keep their format 1 branches (header parsing
   is needed for detection and the disguised-header rule).
5. **`AnyManifest`** keeps its one variant `V2` (exit 1 as written); the `let … else` patterns
   on it became irrefutable and were simplified.
6. **Test support.** The full-state writer path and `MirroredDurable` live in
   `rizzdb-log/src/testing/full_state.rs`, re-exported from `testing`; the moved items are
   `#[doc(hidden)]` (the `testing` module itself stays documented). `Checkpointer` gained
   `pub(crate)` accessors `vfs()` and `probe()` for the moved `impl` block, and
   `Durable::append_validated` became `pub(crate)`. `DurableState::encode`/`decode` stay (the
   state codec; the P0 fixture writes it).
7. **Tests changed in place** (same names; their format 1 parts now assert the refusal):
   `codec::tests::record_round_trip_and_determinism`,
   `codec::tests::format_1_golden_bytes_and_kind_version`,
   `wal::tests::format_byte_corrupted_to_1_is_corruption`, `wal::tests::pre_filter_offsets_per_format`,
   `wal::tests::payload_of_the_other_format_is_not_a_valid_frame`,
   `wal::tests::format_1_segments_then_format_2_replay`,
   `manifest::tests::newest_valid_manifest_spans_both_formats`,
   `manifest::tests::unknown_versions_are_unsupported_not_invalid` (one more case: a genuine
   v1 manifest), and `recovery_v2::the_pre_replay_lease_is_written_once_before_replay` (its
   upgrade-path assertion removed).

### Item 2 (`TestHooks`)

1. `TestHooks` is defined beside `EngineConfig` in `lib.rs` (item 3 moves both to
   `config.rs`); the moved fields keep their types and doc comments, the per-field
   `#[doc(hidden)]` became one on the struct and one on `EngineConfig::test`. `Debug` prints
   `test` as a nested struct.
2. 53 struct literals in 26 files were rewritten mechanically (brace-aware script) and 44 field
   accesses fixed from the compiler's spans (fewer sites than the spec's estimate of 240:
   many tests share helper configs). A literal whose
   base is not `EngineConfig::default()` (17 sites, for example `..config()`) takes
   `..<base>.test` so the helper's own hooks are kept; the base expression is evaluated twice
   there (all are pure config constructors).
3. Doc references `EngineConfig::<hook>` became `TestHooks::<hook>`.
4. Pre-existing, not changed by this phase: seed 17857026862760873245 of
   `rizzdb-txn::differential representations_load_after_crash` runs about 11 minutes (a
   commit after the simulated halt waits in LSM write admission in slices until storage
   progresses) and is killed by nextest's slow-test termination in a full run. It behaves the
   same at `c8873ea` (passes after 660 s).

### Item 3 (`lib.rs` split)

1. **Result.** `lib.rs` is 587 lines, 579 of them non-test (target ≤ 1 200). New modules:
   `config.rs` 238, `open.rs` 450, `accessors.rs` 247, `ddl.rs` 449,
   `checkpoint_capture.rs` 796, `maintenance.rs` 370, `retention.rs` 152, `lsm_control.rs`
   136, `stats.rs` 107; tests `lib_tests.rs` 507 and `checkpoint_capture_tests.rs` 208.
2. **Tests keep their names** (exit 5's `nextest list` equality wins over "the tests move
   with the code they test"): `mod tests` moves to `lib_tests.rs` and `mod derived_tests`
   (the install's derived-entry rules) to `checkpoint_capture_tests.rs`, both declared at the
   crate root with `#[path]`, as `index_file.rs` does. The functions they call across the
   new boundary (`check_full_state_file`, `derived_entry`, `check_derived_file`) became
   `pub(crate)` and are imported by path; names only the tests used are imported in the test
   modules.
3. **Placement where the table is ambiguous.** `from_parts` is in `open.rs` (per the table;
   `lib.rs` keeps `Engine::start`/`create`/`open`, the `EngineInner` struct and the commit
   sections); the two component error helpers (`component_mismatch`, `lsm_unsupported`) moved
   with the authority constructors. `RetentionStats` and `RetentionCounters` are in
   `retention.rs`; `RetentionBudget` in `config.rs`. Coverage, lifecycle, stats, delta and
   dirty-set accessors of projections and indexes are in `accessors.rs`; rebuilds,
   `rewrite_projection`, `compact`, the waits and the per-representation task helpers in
   `maintenance.rs`. `rep_persist` stayed with the capture, `table_last_mutation`,
   `wal_segment_size` and `sync_stats` went to `stats.rs`. `visible_ts`, `poisoned`,
   `recovery_report`, `clock`, `work_batch` and the authority lookups stay in `lib.rs`.
4. **Visibility.** Items moved out of the crate root are re-exported from `lib.rs` under
   their old paths (`pub use` for public ones such as `RepresentationBytes`,
   `RetentionStats`, `CaptureProbe`, `CheckpointHook` and the config types; `pub(crate) use`
   for `EngineSource`, `CaptureProbeCell`, `CapturedTable`, `CheckpointCapture`,
   `CheckpointKind`, `write_and_install`, `RetentionCounters`). Widened to `pub(crate)`, each
   because another module or a test file uses it: the types `CheckpointKind`,
   `CaptureProbeCell`, `RetentionCounters` and its field `cancelled_compactions`; the
   functions `component_mismatch`, `lsm_unsupported`, `derived_entry`, `check_derived_file`,
   `check_full_state_file`; the methods `add_rep`, `rep_ids`, `rep_mutex`, `spawn_task`,
   `stop_tasks`.
5. **Check.** Comparing the multiset of code lines (imports, blanks and visibility
   qualifiers ignored) of `lib.rs` at `79a93c4` with the split files shows only the module
   declarations, the new `impl EngineInner {` wrappers and one doc link
   (`[SimClock](crate::SimClock)`).

### Item 4 (verification)

1. **Definition of done** at `d51fd42`: `fmt`, `clippy -D warnings`, `check-disallowed`,
   `nextest` (836 passed, 1 skipped), doctests, loom (`rizzdb-txn`, `rizzdb-column`,
   `rizzdb-lsm`: 32 passed), `cargo doc -D warnings` and `RIZZDB_LSM_TINY=1 nextest` (836
   passed) all pass.
2. **`cargo nextest list --workspace`**, `c8873ea` (840 tests) against `d51fd42` (836): only
   these differ; the list is unchanged by items 2 and 3.

   Deleted (each tested the removed P0 upgrade or P0 reading):

   | Test | Legacy feature |
   | --- | --- |
   | `rizzdb-log checkpoint::v2_tests::upgrade_mode_writes_no_manifest_and_deletes_nothing_before_the_repersist` | `Checkpointer::upgrading` (unleased ids, no deletion before the re-persist) |
   | `rizzdb-log checkpoint::v2_tests::p0_checkpoints_load_and_corruption_is_detected` | the P0 checkpoint loader (`load_checkpoint`) |
   | `rizzdb-log wal::tests::p0_database_opens_and_continues_in_format_2` | replay of a WAL format 1 database and continuation in format 2 |
   | `rizzdb-log::recovery_v2 a_p0_database_is_upgraded` | the log-level upgrade (synthesized manifest, re-persist, P0 files deleted) |
   | `rizzdb-log::recovery_v2 upgrade_crash_at_every_operation` | crashes during the upgrading recovery |
   | `rizzdb-txn::recovery_v2 p0_databases_upgrade_through_the_engine` | the engine upgrade of both P0 shapes |
   | `rizzdb-txn::recovery_v2 p0_database_upgrades_and_mixes_with_new_tables` | an upgraded database with new tables beside the upgraded ones |
   | `rizzdb-txn::recovery_v2 upgrade_crash_at_every_operation_through_the_engine` | crashes during the engine's upgrading recovery |

   Added (refusal tests; each asserts that every file is still there, with its content):
   `rizzdb-log::recovery_v2 open_and_create_refuse_a_v1_manifest`,
   `rizzdb-log::recovery_v2 open_and_create_refuse_a_p0_checkpoint`,
   `rizzdb-log::recovery_v2 open_and_create_refuse_a_format_1_wal` and
   `rizzdb-txn::recovery_v2 p0_databases_are_refused_through_the_engine`.
3. **Performance** (exit 5): `rizzdb-experiment latency --seconds 30 --storage lsm`, three
   runs each, one at a time with no build running, on the same host; `c8873ea` built in a
   separate worktree. `commit()` p50 (`single_row_commit`):

   | Build | Run 1 | Run 2 | Run 3 | Median |
   | --- | --- | --- | --- | --- |
   | `c8873ea` | 59.133 µs | 60.393 µs | 54.318 µs | 59.133 µs |
   | `d51fd42` | 52.557 µs | 58.599 µs | 57.417 µs | 57.417 µs |

   The median differs by −2.9 % (≤ 10 %).
4. Commits by another session (Phase 20 docs: `8af4d2e`, `85be844`, `d471707`) landed on
   `main` between `c8873ea` and item 1; they touch no code.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent review | 1 Deleting `MirroredDurable` and its tests loses recovery coverage no engine test has | `MirroredDurable` kept as test support; only format-1/P0 cases deleted (exit 2) |
| spec | agent review | 2 Removing format-1 recognition lets `bootstrap` delete P0 data | `holds_data` keeps detection; refusal on `open` and `create`, no file removed (exit 1) |
| spec | agent review | 3 Format branches ambiguous (disguised header) | Rule stated in exit 1 and "Removal order" |
| spec | agent review | 4 Refusal test needs deleted fixtures | Fixtures kept (exit 2) |
| spec | agent review | 5 `Option<FileRef>`, unlisted consumers, ADR-0018 | Stay `Option`; full writer path listed as kept; ADR-0018 amended |
| spec | agent review | 6 ≤ 1 200 lines not reachable as specified | `open.rs`, `accessors.rs`, `lib_tests.rs`; target counts non-test code |
| spec | agent review | 7 `TestHooks` types and defaults wrong; plan deviation; bench uses | Types kept, hand-written `Default`, deviation recorded (row 9) |
| spec | agent review | 8 Performance criterion not checkable | Commands, runs, statistic named; `nextest list` diff |
| spec | agent review | 9 `pump_batch` edits a test | Listed in "Removal order" |
| 1–4 | code review | 1 A crash of the old upgrade between installing the re-persist manifest and creating the format 2 segment leaves a final format 1 segment; it is now refused | Accepted under D2 (no compatibility); nothing is deleted, and the old binary can finish the upgrade. Recorded here |
| 1–4 | code review | 2 `create` on an existing database read every WAL segment (legacy scan first) | `bootstrap` checks the newest valid manifest first; a v1 manifest counts as a database; only a manifest-less directory pays for the scan |
| 1–4 | code review | 3 No test for a torn format 1 segment alone (implementation note 2) | `open_and_create_refuse_a_torn_format_1_segment`; the error kind after an invalid-header segment (`Unsupported` vs `WalCorrupted`) left as is |

## Retro

- The split into modules was mechanical and reviewable as pure moves (code-line comparison);
  keeping test paths stable (`#[path]`) made the `nextest list` diff an exact check.
- The legacy refusal is the delicate part: every check that reads a directory runs before
  `bootstrap` removes anything; the code review re-traced each path.
- The slow seed 17857026862760873245 of `representations_load_after_crash` (≈ 11 min, LSM
  write admission after a simulated halt) predates the phase; it is tracked for Phase 20,
  whose admission and drain changes touch that path.
