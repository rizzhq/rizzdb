# Phase 19 — Engine decomposition and legacy removal

- **Status:** Approved (2026-11-14, by agent judgment after one agent review round with 9
  findings, all resolved below; [P2 decision log](../p2-decision-log.md) row 9)
- **Plan section:** [`docs/p2-plan.md#phase-19--engine-decomposition-and-legacy-removal`](../p2-plan.md)
- **ADRs:** none new. Decision D2 (no compatibility) removes the P0 upgrade, which ADR 0018
  decided ("Upgrade and replay details", rule 11), and WAL format 1 (ADR 0002). ADRs 0002, 0012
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
     `ComponentFileWriters`, `recover_full_state`). They move into `nexdb-log`'s `testing`
     module (`#[doc(hidden)]`). They drive the log crate's own recovery tests (`crash.rs`
     loops, `recovery.rs`, `recovery_v2.rs`), which cover behaviors no engine test covers:
     `ManifestMissing`, replay gaps, the lease and cleanup cases, multi-cycle crashes with
     segment rollover (review finding 1). Only their format-1 and P0 cases are deleted.
   - **The legacy fixtures** `write_p0_checkpoint`, `write_manifest_v1` and the `wal_format`
     switch, which the refusal tests need.
   - **`SystemEntry.file` and `FullStateEntry.file` stay `Option`:** no manifest format change.

3. **`lib.rs` split.** `crates/nexdb-txn/src/lib.rs` keeps the crate docs, module list and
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
     `#[cfg(any(test, feature = "testing"))]` as the plan says. `nexdb-bench` sets `work_batch`
     and `load_representations` for measurements, and a feature flag would complicate every
     consumer (decision log row 9).
5. **No behavior change.**
   - The full definition of done passes.
   - `cargo nextest list --workspace` before and after differs only by the deleted
     format-1/P0 tests and the new refusal tests, each listed in the implementation notes.
   - `nexdb-experiment latency --seconds 30 --storage lsm`, three runs each at Phase 18's last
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
   `nexdb-log::testing`.
2. **Remove format 1.** In `codec.rs` and `wal.rs`:
   - a genuine format-1 header decodes to `Unsupported`;
   - the disguised-header rule (`wal.rs` `disguised_format_2`) is unchanged.

   Manifest v1 decoding becomes `Unsupported` (`AnyManifest` keeps only v2). Recovery planning
   loses `legacy`, `upgrade` and `synthesize`.
3. **Clean up the engine.** `recovery.rs` and `lib.rs` lose the `legacy` rows parameter, the
   upgrading lease bypass and the re-persist trigger.
4. **Tests.** Deleted:
   - the P0 upgrade tests in `nexdb-txn` `tests/recovery_v2.rs`;
   - the upgrade cases in `nexdb-log`;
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

- **Definition of done.** The full DoD, including loom and `NEXDB_LSM_TINY`.
- **New refusal test.** Format 1 and P0 inputs are refused with `Unsupported`.
- **Inventory.** The implementation notes list the deleted tests, each with the legacy feature
  it tested.
- **Performance check.** Exit 5's comparison, run on the same host before and after.

## Open questions

None.

## Work items

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Stop reading format 1, manifest v1 and P0; move `MirroredDurable` to test support | Exit 1, 2; refusal tests | — | Pending | |
| 2 | `TestHooks` | Exit 4 | — | Pending | |
| 3 | Split `lib.rs` | Exit 3 | 1, 2 | Pending | |
| 4 | Verification | Exit 5 | 3 | Pending | |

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
   `nexdb-log/src/testing/full_state.rs`, re-exported from `testing`; the moved items are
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
   `nexdb-txn::differential representations_load_after_crash` runs about 11 minutes (a
   commit after the simulated halt waits in LSM write admission in slices until storage
   progresses) and is killed by nextest's slow-test termination in a full run. It behaves the
   same at `c8873ea` (passes after 660 s).

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent review | 1 Deleting `MirroredDurable` and its tests loses recovery coverage no engine test has | `MirroredDurable` kept as test support; only format-1/P0 cases deleted (exit 2) |
| spec | agent review | 2 Removing format-1 recognition lets `bootstrap` delete P0 data | `holds_data` keeps detection; refusal on `open` and `create`, no file removed (exit 1) |
| spec | agent review | 3 Format branches ambiguous (disguised header) | Rule stated in exit 1 and "Removal order" |
| spec | agent review | 4 Refusal test needs deleted fixtures | Fixtures kept (exit 2) |
| spec | agent review | 5 `Option<FileRef>`, unlisted consumers, ADR 0018 | Stay `Option`; full writer path listed as kept; ADR 0018 amended |
| spec | agent review | 6 ≤ 1 200 lines not reachable as specified | `open.rs`, `accessors.rs`, `lib_tests.rs`; target counts non-test code |
| spec | agent review | 7 `TestHooks` types and defaults wrong; plan deviation; bench uses | Types kept, hand-written `Default`, deviation recorded (row 9) |
| spec | agent review | 8 Performance criterion not checkable | Commands, runs, statistic named; `nextest list` diff |
| spec | agent review | 9 `pump_batch` edits a test | Listed in "Removal order" |

## Retro
