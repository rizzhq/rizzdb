# Phase 29a log

Spec: [phase-29a-deletion.md](../phase-29a-deletion.md). Every claim here rests on **local
checks only** until GitHub Actions starts jobs again (row 81).

## Implementation notes

- **2026-11-26, inputs.** The spec was written from a read-only inventory of `crates/` taken
  at `a3408af` (definitions, callers and line counts of every item of the plan's Phase 29).
- **2026-11-26, item 1 (`scripts/count-lines.sh`).** Classes as in the spec. The test path list
  is every file reached only through a `mod` under `cfg(test)`/`cfg(all(test, loom))` at
  `701dfc3` (19 files, found by the `mod` declarations and their `#[path]` attributes); the
  support list is the spec's six files. Interpretations: "comment-only" is a line whose first
  non-blank characters are `//` (the crates have no line that starts with `/*`); the inline
  rule lets further column-0 attributes (`#[allow(…)]`, `#[path]`) sit between the `cfg` line
  and `mod name {`, and counts the attribute lines with the module; a `cfg(test)` on an
  `impl` or `fn` is not a module and stays in its file's class. A listed file that no longer
  exists counts zero. Baseline at `701dfc3` (before any deletion):

  ```text
  crate          production    support       test
  rizzdb-bench         11794          0       2184
  rizzdb-column         1092          0        658
  rizzdb-core           3262          0       2781
  rizzdb-log            8431       1174      12630
  rizzdb-lsm            8204          0       7344
  rizzdb-query          2630          0       4733
  rizzdb-txn           21960       1674      38100
  total               57373       2848      68430
  ```

  `scripts/check-scripts.sh` fails locally on findings in `gce-startup.sh`,
  `check-disallowed.sh` and `fetch-refs.sh` with ShellCheck 0.11.0 (not this item's files;
  `shellcheck scripts/count-lines.sh` is clean); suggestion box.
- **2026-11-26, item 1 committed** as `63c28dd`.
- **2026-11-26, item 2 (manifest format check).** Commits `c8cecc5` (the error), `5475b61`
  (code, unit tests, ADR-0036 and ADR-0018 amendments), `89b89e2` and `cda40ce` (table tests, log
  layer and engine). `scripts/count-lines.sh` at `cda40ce`: production 57 238 (−135 against
  the baseline), support 2 837 (−11), test 68 444 (+14); `rizzdb-log` production 8 431 → 8 274,
  `rizzdb-core` 3 262 → 3 284 (the new variant and `FormatKind`).
  - Deleted: `MANIFEST_MAGIC` (format 1) and `MANIFEST_V2_MAGIC..V7_MAGIC`, the seven
    `MANIFEST_V*_UNSUPPORTED` strings, `OLD_MANIFEST_REASONS`, `is_old_manifest_reason`, the
    format 1 `Manifest` struct and `encode`, `AnyManifest` (with `n()`, `checkpoint_ts()`),
    `CHECKPOINT_MAGIC`, `legacy_database`; and, because `legacy_database` was their only
    caller, `format_6_unsupported`, `format_6_payload_format` and `PAYLOAD_5_UNSUPPORTED`
    (listed by the spec under the WAL deletions). Test encoders `write_p0_checkpoint`,
    `write_manifest_v1`, `manifest/tests.rs::old_format`. `legacy_unsupported` stayed until
    item 3 (its remaining callers were WAL code).
  - Rewritten tests (each a test of current behaviour that used a deleted encoder or a deleted
    error text): `manifest::tests::{byte_level_rules_are_named,
    newest_valid_manifest_spans_both_formats, unknown_versions_are_unsupported_not_invalid}`
    (byte patches; errors compared as `Error` values); `wal::review_b4_tests::{
    a_manifestless_phase_25a_wal_is_refused_and_kept,
    a_manifestless_newer_payload_wal_is_refused_and_kept}` (now `ManifestMissing`),
    `format_6_frames_hold_data_whatever_their_payload` (its asserts on the deleted
    `format_6_payload_format`/`format_6_unsupported` dropped). Log `recovery_v2`:
    `open_and_create_refuse_a_v1_manifest` → `a_manifest_of_another_format_is_refused_on_its_format_byte`;
    `open_and_create_refuse_a_p0_checkpoint`, `open_and_create_refuse_a_torn_format_1_segment`
    and the manifest-less half of `open_and_create_refuse_a_format_1_wal` →
    `a_manifestless_directory_that_holds_data_is_refused`; its other half →
    `a_format_1_segment_under_a_current_manifest_is_refused` (replaced again in item 3). Engine
    `recovery_v2`: `p0_databases_are_refused_through_the_engine` → the manifest table and
    `a_manifestless_directory_that_holds_data_is_refused_through_the_engine`;
    `a_database_written_before_phase_25b_is_refused`, `manifest_v5_is_refused_and_nothing_deleted`,
    `manifest_v6_is_refused_and_nothing_deleted`, `v7_manifest_is_refused`,
    `newer_manifest_is_refused` and the manifest half of `refuses_older_generation` →
    `a_manifest_of_another_format_is_refused_through_the_engine` (every storage, opened twice);
    the segment half stayed as `refuses_an_older_segment` until item 3. No test was deleted
    without a rewrite.
  - Tests first: the table tests were written before the code change; a mutation that made
    `decode_outcome` return `Invalid` for format bytes below 8 (today's fallback for a
    CRC-invalid older file) fails all five manifest tests.
  - Interpretations: `checkpoint_name` moved to `rizzdb_log::testing` (test support, not a
    `cfg(test)` module: the integration tests of both crates use it); `rewrite_manifest_format`
    now only sets byte 7; `patch_payload_format` (a frame patcher, CRC recomputed) was added
    beside the spec's `patch_segment_format` for the payload rows; the entry-level
    `Error::Unsupported` text ("written by a newer binary") moved from `newest_valid_manifest`
    into `decode_outcome` unchanged. `5475b61` has ≈ 1 430 changed lines (1 073 deletions):
    removing `AnyManifest` and the test encoders breaks every test file that used them, so the
    code and their adaptations land together; the table tests are separate commits.
- **2026-11-26, item 3 (WAL segment and payload format check).** Commits `b58991f` (code,
  unit tests, ADR-0018's second amendment), `6c7b4d3` and `39e297d` (table tests).
  `count-lines.sh` at `39e297d`: production 57 058 (−180 against item 2, −315 against the
  baseline), support 2 816 (−21; −32), test 68 380 (−64; −50); `rizzdb-log` production 8 094.
  - Deleted: `FORMAT_2..5`, `FORMAT_3/4/5_UNSUPPORTED`, `HEADER_LEN_V1`, `FRAME_HEADER_V2`,
    `SegmentHeader::{header_len, frame_header_len, record_format}` and the format 1 header and
    unsalted frame CRC, `is_format_1_segment`, `disguised_format_2`, `old_format_unsupported`,
    `newer_segment_format`, `newer_format_unsupported`, `newer_payload`,
    `WalReader.newest_format` (the "older format after a newer one" check), `current_seen` in
    `replay_bytes`, `legacy_unsupported`, `frame_at` (production; a test helper now); codec
    `FORMAT_1`, `PAYLOAD_FORMAT_2..5`, `encode_record_as`, `decode_record`'s
    `expected_format` parameter and its per-format branches; `write_segment`'s `format`
    argument (and `write_wal`'s), `FixtureBuilder::wal_format`, the test writer
    `write_format_1`.
  - Rewritten tests: `wal::tests::{format_2,format_3,format_4,format_5}_segments_are_refused`
    and `format_1_segment_after_format_2_is_corruption` → `segments_of_another_format_are_refused`
    (formats 1–5, 7, 255; with frames and header only; first or after a current segment;
    covered ones skipped unread); `newer_formats_are_refused_and_torn_headers_stay_torn`,
    `crc_valid_frames_that_do_not_decode_are_corruption` (payload 5 → `UnsupportedFormat`,
    plus 0–4 and 255); `format_byte_corrupted_to_1_is_corruption` →
    `format_byte_corrupted_to_1_is_refused` (`UnsupportedFormat { found: 1 }`, with frames,
    header only and shorter than 16 bytes); `pre_filter_offsets_per_format` →
    `pre_filter_offsets` (the payload byte is no longer filtered); `format_1_segments_then_format_2_replay`
    → `p0_segments_covered_or_read`; `review_b4_tests::crc_valid_frame_after_a_tear_that_does_not_decode`
    (payload 0–5, 7, 255 at the torn-group site → `UnsupportedFormat`) and
    `format_6_frames_hold_data_whatever_their_payload` (payload 0–4 now hold data); codec
    `record_round_trip_and_determinism`, `decoding_arbitrary_bytes_never_panics`,
    `decoding_mutated_records_never_panics`, `decoding_bytes_after_a_valid_prefix_never_panics`
    (their format 1 variants dropped) and `format_1_golden_bytes_and_kind_version` →
    `format_byte_and_kind_version`; engine `a_payload_5_record_or_a_projection_change_under_a_v7_manifest_is_corruption`
    (its payload 5 case → `UnsupportedFormat`). Log `recovery_v2`:
    `a_format_1_segment_under_a_current_manifest_is_refused` →
    `a_segment_of_another_format_is_refused_under_a_manifest`; new
    `a_record_payload_of_another_format_is_refused_under_a_manifest`,
    `a_manifestless_header_followed_by_zeros_is_no_database`; the manifest-less test gains the
    older-segment and payload 0–4 rows. Engine `recovery_v2`:
    `databases_before_phase_22/23/24b_are_refused` with `refuses_an_older_segment` →
    `a_segment_of_another_format_is_refused_through_the_engine` and the manifest-less rows;
    new `a_record_payload_of_another_format_is_refused_through_the_engine`,
    `a_manifestless_header_followed_by_zeros_is_no_database_through_the_engine`.
  - Deleted tests, with the deleted code they tested: `wal::tests::payload_of_the_other_format_is_not_a_valid_frame`
    (format 1 framing and `encode_record_as(FORMAT_1)`); the format 1 and formats 2–4 parts
    of `format_2_header_layout` (the 16-byte header, `record_format`) and of
    `frame_crc_mixes_in_the_salt` (the unsalted format 1 CRC); the genuine-format-1 part of the
    old `format_byte_corrupted_to_1_is_corruption` (`disguised_format_2`,
    `is_format_1_segment`); the format 1 golden bytes of the codec test (`encode_record_as`).
  - Tests first: before the code change the new table tests failed only on the error
    variant (`WalCorrupted`/`Unsupported` instead of `UnsupportedFormat`), except where the
    spec is stricter than before: a manifest-less header-patched older segment, with data or
    header only, was `NotADatabase` (and `create` would have deleted it). Mutations: making an
    older/newer/P0 segment hold no data fails the two manifest-less tests and
    `newer_formats_are_refused_and_torn_headers_stay_torn`; dropping `replay_bytes`' classifier
    fails both segment table tests (a later segment's refusal then comes after the lease
    extension and changes the manifest).
  - **Interpretation to confirm (the spec's invalid row):** the table says an invalid header is
    torn "if every byte after the 28-byte header area is zero … as today", but today's
    `torn_header` uses a 16-byte area when byte 7 is 1, and round 1's resolution says "the
    16-byte area for byte 7 = 1 stays". With the magic such a header is now P0, never invalid;
    without the magic, a 28-byte area would make a segment torn (and deletable by `create`)
    that is refused today (non-zero bytes only in 16..28). Kept as today: the area is 16 when
    byte 7 is 1, 28 otherwise.
  - Other interpretations: `SegmentHeader` keeps its `format` field (always 6 when parsed;
    `parse` returns only current headers); `previous_salt` (the salt a new segment avoids)
    stops at the newest valid header of another format and returns none, where formats 2–5
    returned their salt (reachable only in a directory recovery refuses before a writer
    exists); the payload rows patch the first frame of segment 5 and the last frame of the last
    segment (log layer), and the first frame of the first and of the last segment with frames
    (engine); "unchanged" for the payload rows compares the WAL segments only, as the spec
    allows. `b58991f` has ≈ 1 770 changed lines (1 166 deletions): `wal.rs`'s production code
    and its in-file test module change together.
  - Grep proof at `39e297d`: `grep -rnE 'FORMAT_[1-5]\b|MANIFEST_V[1-7]|PAYLOAD_FORMAT_[2-5]|AnyManifest|legacy_database|legacy_unsupported|encode_record_as|HEADER_LEN_V1|CHECKPOINT_MAGIC|write_p0_checkpoint|write_manifest_v1|wal_format' crates`
    finds nothing.
- **2026-11-26, items 2–3 verification (local checks only).** On `39e297d`: the per-push
  checks before each push (`--profile ci`: 1 260/1 260 at `b58991f`; the only failure seen
  in these runs was the load-sensitive `eshop_paced_analytics_skips_above_its_capacity`, at
  `701dfc3`+item 1 and at `5475b61`, which passed when rerun alone; suggestion box);
  `cargo nextest run --workspace -E 'package(rizzdb-log) | binary(recovery_v2) | binary(crash_loop)'`
  (full profile): 317/317 passed; loom (`rizzdb-txn`, `rizzdb-column`, `rizzdb-lsm`, release):
  2 + 7 + 40 passed, no warning; `cargo clippy --workspace --all-targets --release -- -D
  warnings`: clean. `scripts/crash-campaign.sh 2900`, `summary.txt`:

  ```text
  crash campaign: seeds 2900-2949 x storage {reference lsm column} x async {0 50} %, --rows 300 --iterations 2, backups on, per-run limit 600 s
  binary: rizzdb-experiment, profile release-checked, commit 39e297d7dbf934eb668c3c0803c16c1b6d4e74b2
  status: complete
  runs: 300, passed: 300, failed: 0, elapsed: 604 s
  ```

  The full tier (tiny-LSM, column-primary, doctests, docs) was not run for items 2–3; it is
  the batch's done gate after the review.

- **2026-11-26, item 4 (export vestiges).** Commit `1cbb8ea` (code, tests, ADR-0038 and ADR-0040
  amendments, the index notes). `count-lines.sh` at `1cbb8ea`: production 56 987 (−71 against
  item 3), support 2 816 (0), test 68 325 (−55); `rizzdb-log` production 8 094 → 8 045.
  - Removed: `ExportMode`, `Exported` and `Vfs::local_dir` from the trait, `StdVfs`, `SimVfs`,
    `CheckedVfs` and the ten test wrappers (`checkpoint/edit_log_tests.rs`,
    `checkpoint/v2_tests.rs`, `wal.rs`'s test module, `tests/vfs_contract.rs`, and
    `carry_forward.rs`, `checkpoint.rs`, `lsm.rs`, `lsm_storage.rs`, `persisted_recovery.rs` of
    `rizzdb-txn/tests`); `Vfs::export(name, len, dest, to) -> Result<u64>` and `copy_export`
    return the bytes copied. `BackupOptions.mode`, `BackupReport.linked_bytes`; the bench's
    `BackupBenchOpts.mode`, the `--copy` flag (binary, usage line, `gce-startup.sh`) and the
    "linked … B" figures of the `backup` report (its gate line, "linked bytes: cut", stays).
  - Changed tests (no test deleted): `vfs_contract::export_contract` (two exports by name
    instead of one per mode; asserts the returned `len`), `sim_vfs_meets_the_contract` and
    `std_vfs_export_copies` (their `local_dir` asserts dropped: they tested `local_dir`),
    `sim_export_requires_durable_bytes`; `checked_vfs::tests::lock_and_exists_are_forwarded`
    (the `local_dir` forwarding assert dropped), `an_export_in_the_commit_section_is_an_engine_bug`;
    `tests/backup.rs::equals_snapshot` (the `linked_bytes == 0` assert dropped: it tested the
    deleted field); `experiments::backup_bench_restores_at_small_scale` (`mode` and the
    `linked_bytes` assert dropped).
  - Interpretation: `BackupOptions` stays as a struct without fields (`#[derive(Default)]`,
    `BackupOptions {}`), so `backup(dest, options)` keeps its signature and every
    `BackupOptions::default()` caller is unchanged; the spec removes only the field. The test
    wrapper in `wal.rs` (its test module) is the only change to the files under review.
- **2026-11-26, item 5 (`Chunk.shadows`, `Representation`, `Reader`, `ApplySink`).** Commits
  `9867e73` (column), `c3d01f8` (`Representation`, `Reader`), `0b35803` (`ApplySink` docs).
  `count-lines.sh` at `0b35803`: production 56 867 (−120 against item 4), support 2 816 (0),
  test 68 285 (−40); `rizzdb-column` production 1 092 → 1 048, `rizzdb-query` 2 630 → 2 579.
  - Removed: `Chunk.shadows`, `Chunk::shadows_below`, `count_bits` (its only caller),
    `DeltaWriter.shadow_prefix`, `shadows_open`, `DeltaRoot.shadow_prefix`,
    `DeltaRoot::reclaimable_at` (no caller outside `view.rs`'s tests); `self.rows.insert(row)`
    stays (its result is now unused). `rizzdb_txn::Representation` and its re-export (no
    implementor). `Reader::{index_lookup, index_range, index_scan, try_index_scan,
    scan_table_columns}`, from the trait, `Txn`'s impl and the three test or bench readers
    (`scan_costs::Recorded`, `streaming::Synthetic`, `differential::Collected`). `Txn` keeps
    all five inherent methods: each has callers of its own (`rizzdb-bench` `crash.rs`,
    `ltm.rs`, `experiments.rs`; `rizzdb-txn`'s tests).
  - Heap-bytes accounting: `DeltaRoot::heap_bytes` drops the `8 * shadow_prefix.len()` term
    (8 bytes per full chunk plus 8). No test pins the figure (`heap_bytes_is_proportional`
    checks bounds, `delta_log_equals_the_oracle` monotonicity; both pass unchanged), so no
    pinned figure changed. **Left for the coordinator:** the chunk term
    `16 * ce + 16 * words` still counts two bit arrays per chunk (`put` and the removed
    `shadows`); the spec names only the prefix, so the term is unchanged and now over-counts
    8 bytes per 64 entries of each chunk. Correcting it to `8 * words` changes the write-buffer
    figure that flushes are triggered on, which the spec does not name.
  - Interpretation: `Reader::table_columns` had a default that returned the collected
    `scan_table_columns` batch; with that method gone the default has nothing to call, so
    `table_columns` is now required. `Txn`, `Recorded` and `Synthetic` already implemented it;
    `differential::Collected` (Phase 21's streamed-vs-collected property, which used the
    default) implements it as the default did, one batch of `Txn::scan_table_columns`. No
    production behaviour changes; an outside implementor that relied on the default must now
    implement `table_columns` (it had to implement `scan_table_columns` before).
  - Changed tests (none deleted): `view::tests::reclaimable_entries_follow_the_horizon` →
    `entries_at_or_below_follow_the_timestamps` (its `reclaimable_at` half dropped: it tested
    the deleted method); the proptest helper `check` (used by `delta_log_equals_the_oracle`)
    loses its `reclaimable_at` comparison against the oracle's prune.
  - `ApplySink` (row 85): doc comments only, from `table.rs`, `lsm.rs` (`index_backfilled`,
    `install_backfill`, `index_is_backfilled`, `set_index_complete`, `index_complete`),
    `build.rs` (`build_advance`'s `Flag` step, `start_index_builds`), `ddl.rs` (the empty
    create), `txn.rs` (the write path's probe, the commit check): `index_backfilled` /
    `index_is_backfilled` are the tree's persisted `Backfilled` state (set by
    `install_backfill`'s manifest edit, at open for a `Ready` index and on the empty create;
    read by `build_advance` to resume after the install); `set_index_complete` /
    `index_complete` are the in-memory completion flag (set in the build's O(1) commit-section
    hold for unique indexes, at open for `Ready` ones and on the empty create; read by the
    unique probe and by `commit`). Both exist because the tree state changes outside the commit
    section and commits are ordered against the flag (ADR-0030 decisions 3–4). No code change.
- **2026-11-26, item 6 (`TableStorage`, `LsmProbe`).** Commit `503c3b3` (code, ADR-0024
  amendment, the index note). `count-lines.sh` at `503c3b3`: production 56 656 (−211 against
  item 5; −717 against the baseline), support 2 816 (0), test 68 285 (0); `rizzdb-txn`
  production 21 940 → 21 729.
  - Removed: `trait LsmProbe` and `trait TableStorage` (`table.rs`) and their impls for
    `LsmAuthority` (`lsm.rs`). Every trait method but three delegated to an inherent method of
    the same name, which remains as the one method: `table`, `config`, `start_storage`,
    `storage_started`, `storage_view`, `trees`, `level0_runs`, `backfill_write`,
    `backfill_merge`, `install_backfill`, `retire_files`, `corruption`, `task_dead`,
    `mark_task_dead`, `mark_explicit_idle`, `flush_step`, `flush_oldest`, `flush_retry_at`,
    `compact_step`, `compaction_retry_at`, `compact_all`, `memtable_merge`,
    `install_memtable_merge`, `spill`, `compact`, `compact_level0`, `status`,
    `group_histogram`, `run_ids`, `set_install_hook`, `set_flush_hook`. The three:
    `TableStorage::freeze(at)` delegated to `freeze_at` (an inherent `freeze()` exists, test
    only), so its three callers (`storage.rs`, `checkpoint_capture.rs`, `lsm_control.rs`) call
    `freeze_at`; `row_runs` and `index_upper_bytes` had bodies, now inherent `pub(crate)`
    methods with those bodies. `Table.storage: Option<Arc<LsmAuthority>>`,
    `TableProbe::lsm() -> Option<&LsmAuthority>`; `storage_tables`, `storage_of`,
    `storage_step`, `freeze_step`, `stall_of`, `lsm_storage`, `with_lsm_probe` take or return
    the type. No test changed.
  - Interpretation: `TableProbe` is a `pub` trait, so `lsm()` returning the `pub(crate)`
    `LsmAuthority` fails `private_interfaces` under `-D warnings`. `LsmAuthority` is now
    `#[doc(hidden)] pub` in its private module (not nameable outside the crate), as `LsmProbe`
    was `#[doc(hidden)] pub` for the same reason; its fields and methods keep their
    visibility. ADR-0024 decision 2's "outside its own module and `open.rs` the engine never
    names `LsmAuthority`" no longer holds (`table.rs`, `storage.rs`, `lsm_control.rs` name
    it); the amendment says so.
  - Kept single-implementor traits, with the spec's reasons: `SyncWriter`, `SyncBuild`,
    `HasLower`, `Queued`, `Tokened` (each has a test or loom double the unit and loom tests are
    written against); `Reader`, `Executor` (the extension point Phase 30b builds on).
    `SyncWriter::as_any_mut` is Phase 29b's.
- **2026-11-26, items 4–6 grep proof** at `503c3b3`: `grep -rnE '\bExportMode\b|\bExported\b|local_dir|linked_bytes|shadow_prefix|reclaimable_at|shadows_below|shadows_open|trait Representation|LsmProbe' crates`
  finds nothing; `\bshadows\b` finds only a doc comment in `rizzdb-lsm/src/run.rs` (an entry
  that "shadows one"); every remaining `TableStorage` under `crates/` is `rizzdb_core::TableStorage`,
  the table's storage-kind enum, which stays (`grep -rnE 'trait TableStorage|dyn TableStorage|table::TableStorage' crates`
  finds nothing); `rizzdb-query` defines none of the five removed `Reader` methods.
- **2026-11-26, items 4–6 verification (local checks only).** Before each push: `cargo fmt
  --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `scripts/check-disallowed.sh`, `cargo nextest run --workspace --profile ci --no-fail-fast`:
  1 266/1 266 at items 4 and 5; at item 6 1 265/1 266, the failure the load-sensitive
  `eshop_paced_analytics_skips_above_its_capacity`, which passed when rerun alone.
  `scripts/check-scripts.sh` (item 4 touched `gce-startup.sh`): ok. After item 6: loom
  (`rizzdb-txn`, `rizzdb-column`, `rizzdb-lsm`, release) 2 + 7 + 40 passed, no warning;
  `cargo clippy --workspace --all-targets --release -- -D warnings`: clean.
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` fails in `rizzdb-log` on two
  intra-doc links from public items to private ones in `wal.rs` (`SEGMENT_FORMAT` →
  `segment_format_error`, `SegmentHeader::parse` → `classify`), from item 3's `b58991f`, not
  fixed here (`wal.rs` is under review); without `rizzdb-log` the documentation builds
  warning-free. The other full-tier commands were not run (the batch's done gate).

- **2026-11-26, item 10, part A (`Bands::from_decoded`).** Commit `b3699c1`.
  `Bands::decoded` (unchecked) is replaced by `Bands::from_decoded(bounds) -> Result<Bands>`:
  1 to 255 bounds, all of one `Value` variant (`std::mem::discriminant`, so no type-dispatch
  name outside the dispatch point), strictly ascending in `Value` order. That is the comparison
  `Bands::check` uses (`w[0] >= w[1]` on `Value`), and every bandable type admits one variant
  (`Decimal` of one scale, which the derived order compares by units; floats are not
  bandable), so every list `Bands::new` accepts is accepted: `band_of_equals_a_linear_search`
  now asserts `from_decoded(bands.bounds()) == bands` for the four bandable types. No persisted
  valid list is newly refused. The typed check stays in `IndexDef::validate`. Errors are
  `InvalidSchema`; the WAL codec maps them to its decode error `band bounds of column C: …`
  (the reader's `WalCorrupted`), the index-file reader to `X11: position P: band bounds: …`
  (`CheckpointCorrupted`). The codec's round-trip strategy generates 1–3 ascending values of
  one variant (a `BTreeSet` filtered to its first value's variant). `state.rs` (the only
  `rizzdb-log` file touched besides `codec.rs`): the replay-validation test's unsorted case
  moved to the decoder test; it now uses well-formed `Date` bounds on the `Int64` column.
  - Tests (written first; with a non-checking stub all three failed, then passed):
    `bands::tests::from_decoded_checks_count_order_and_variant` (empty, 256, unsorted,
    duplicate, mixed variants, `Null` with `Int64`; 255 accepted; type-free acceptance of a
    text list and of mixed decimal scales, refused by `admits`),
    `codec::tests::invalid_band_bounds_fail_at_decode` (unsorted, duplicate, mixed variants;
    255 bounds decode), new cases in `index_file::tests::banded_positions_x5_x6_and_x11`
    (unsorted, duplicate, mixed). Interpretation: an empty or a 256-entry list cannot be fed to
    either decoder (the count is a `u8` and 0 means unbanded), so those two cases are tested on
    `from_decoded` only.
  - Checks before the push: fmt, clippy, `check-disallowed.sh`, `--profile ci` 1 268/1 268.
    `count-lines.sh` at `b3699c1`: production 56 692, support 2 816, test 68 370 (`rizzdb-core`
    production 3 311).
- **2026-11-26, item 10, part B (`Column` private fields): stopped by the performance guard,
  not pushed.** The implementation is complete locally and kept as a patch for the
  coordinator (not in the repository): `data` and `validity` private; `data()`, `validity()`,
  `into_parts()` (`#[inline]`); `Column::typed` and `Column::new` check in every build, by an
  unconditional panic (they return `Self` and every caller builds from engine data; the
  message names the mismatch), that the variant stores the type and the lengths agree;
  `Column::from_parts(t, data, validity) -> Result<Column>` (`InvalidValue`) for decoders,
  with no caller yet (every decoder appends through `append_with`); `append_with` checks the
  variant and both lengths once after `f`. One helper beyond the spec's list:
  `ColumnVec::push_value(&mut self, &Value) -> bool` (the body of `Column::push`, which now
  calls it), so a decoder inside `append_with` can push a text or NULL value. Access sites
  changed (accessor, `append_with`, `push_value` uses): `rizzdb-lsm` 25, `rizzdb-query` 21,
  `rizzdb-txn` 7, `rizzdb-bench` 4, `rizzdb-column` 1, `tests/model` 1; `ValueChunk::get`,
  `decode_range`, `select_i64` and `gather` each wrap their existing body in one
  `append_with`. 16 files, +411/−191. Verified on the patch: fmt, clippy (debug and release),
  `check-disallowed.sh`, `--profile ci` 1 274/1 274, the full-profile differentials
  (`-E 'test(/differential|matches_the_model|matches_model|equals/)'`) 44/44; a mutation that
  disables the length rule fails the four new length tests.
  - **Timing.** Binaries: `cargo build --release -p rizzdb-bench`, "before" at `b3699c1`, "after"
    with the patch. Database loaded once by the before binary:
    `rizzdb-experiment eshop-analytics --dir D --lines 1000000` (no CSV, no DuckDB). Each run:
    `rizzdb-experiment eshop-analytics --dir D --lines 1000000 --reuse`, its "warm median of 5"
    of Q2 and Q3 (ms). Runs interleaved (the first four sets before-then-after, the rest ABBA),
    later sets under `nice -n -20`. The 4-vCPU host ran review jobs throughout (load 3.5–9.7).
    Per set: min/median/max over the runs, the median difference, and the median of the paired
    after/before ratios. "after" is a variant where named: `same` is the before binary again
    (A/A control); `v0` is the patch without its `encoding.rs` change (fields made `pub` for the
    build); `v2` puts only the FOR fast path in its own `append_with`; `v7` also hoists the FOR
    base out of the unpack loop; `v8` moves `decode_range`'s body into a method the closure
    calls.

    | Set | Runs | Q2 before | Q2 after | Q2 Δ median, paired | Q3 before | Q3 after | Q3 Δ median, paired |
    | --- | --- | --- | --- | --- | --- | --- | --- |
    | patch, BA | 5 | 11.80/14.33/17.34 | 12.71/17.02/19.69 | +18.8 %, 1.135 | 8.26/11.12/13.00 | 9.32/12.69/15.00 | +14.1 %, 1.154 |
    | patch, BA | 15 | 9.88/15.94/20.41 | 9.55/13.25/21.43 | −16.9 %, 0.892 | 7.83/13.06/15.70 | 8.38/9.97/17.28 | −23.6 %, 0.829 |
    | patch, BA | 41 | 7.87/12.19/22.50 | 8.94/12.94/26.76 | +6.1 %, 1.055 | 6.61/10.65/17.86 | 6.68/10.24/22.04 | −3.9 %, 0.881 |
    | patch, ABBA | 61 | 7.53/10.84/16.25 | 7.91/10.82/19.14 | −0.2 %, 1.022 | 6.97/8.69/14.32 | 6.10/8.71/14.63 | +0.3 %, 1.005 |
    | patch, ABBA | 61 | 7.84/11.99/19.58 | 8.15/13.14/21.08 | +9.5 %, 1.045 | 6.16/10.28/16.58 | 6.26/10.14/16.57 | −1.3 %, 0.997 |
    | patch, ABBA (protocol size) | 5 | 9.67/10.66/10.78 | 10.30/12.37/17.93 | +16.0 %, 1.160 | 8.15/8.47/9.68 | 8.32/8.77/12.36 | +3.6 %, 1.036 |
    | patch, ABBA, nice | 101 | 7.28/9.77/20.71 | 8.15/10.03/17.43 | +2.6 %, 1.040 | 5.74/7.42/13.98 | 6.08/7.55/15.18 | +1.8 %, 1.028 |
    | patch, ABBA, nice | 101 | 7.38/9.90/24.18 | 7.49/10.33/21.60 | +4.4 %, 1.035 | 6.26/7.82/19.86 | 6.18/7.72/15.47 | −1.2 %, 0.989 |
    | same (A/A), nice | 101 | 7.30/10.01/24.82 | 7.24/10.09/22.23 | +0.8 %, 1.005 | 5.77/7.84/18.48 | 5.87/8.04/18.82 | +2.6 %, 1.014 |
    | v0, nice | 101 | 7.27/9.99/25.59 | 7.14/9.66/25.19 | −3.3 %, 0.990 | 5.71/7.36/14.40 | 5.63/7.39/21.79 | +0.5 %, 1.007 |
    | v0, nice | 101 | 7.48/10.17/19.38 | 7.31/9.76/20.57 | −4.1 %, 0.982 | 6.13/7.78/17.16 | 5.68/7.70/15.84 | −1.1 %, 0.986 |
    | v2, nice | 101 | 7.45/10.00/23.39 | 8.13/10.43/28.83 | +4.2 %, 1.063 | 5.70/7.88/24.19 | 5.56/7.80/19.61 | −0.9 %, 0.987 |
    | v7, nice (load 9.7) | 101 | 7.40/11.00/27.32 | 8.23/12.03/35.64 | +9.3 %, 1.105 | 5.93/8.38/21.45 | 5.96/8.76/23.48 | +4.6 %, 1.030 |
    | v8, nice | 101 | 8.48/10.74/19.92 | 7.68/10.86/26.10 | +1.1 %, 1.014 | 5.86/8.55/17.87 | 5.81/8.56/18.83 | +0.1 %, 1.016 |
    | v8, nice | 101 | 7.42/10.43/19.09 | 7.87/10.96/22.34 | +5.1 %, 1.046 | 5.62/8.22/15.84 | 5.97/8.34/16.98 | +1.5 %, 1.004 |

    Reading: a 5-run median on this host moves by ±15–20 % between identical sets, so the
    protocol's figure cannot resolve 3 %. Over the 101-run sets Q3 is level, and Q2 with the
    `encoding.rs` change (patch, v2, v8) is 1–5 % slower by median and 1.4–6 % by paired ratio,
    while `v0` (everything else of the patch) is level or faster and the A/A control is
    within 1 %. The guard's stop applies (the protocol set and several large sets are above
    3 % for Q2); part B is not pushed, and the coordinator decides (a quiet host, or accepting
    the figure).

- **2026-11-26, fixes of the `ultra` review of items 2–3.** Commits `1dc305d` (F2, the byte-0
  rule), `22c7fe2` (F1, F3, F5, F6, F8; tests and doc comments only, no behaviour change),
  `678b77f` (F4, the six ADR amendments and index notes).
  - **F2, the old behaviour reproduced.** Before Phase 29a (`63c28dd`), `decode_outcome` for
    the magic prefix with byte 7 in 0–7 checked the whole-file CRC first: a mismatch was
    `Invalid` (torn), a CRC-valid byte 0 `Unsupported("manifest format 0")`. `1dc305d` does
    the same for byte 0 only (`check_crc` before the format byte); 1–7 and above 8 stay
    `UnsupportedFormat` on the magic alone. The pre-phase outcome of the new row's
    directories was established by running a scratch test (not committed) on a worktree of
    `63c28dd`, for each of the four torn files (the magic's first five bytes then zeros at
    8, 512 and a real manifest's length; a real manifest with byte 7 = 0 and its CRC invalid)
    written as `MANIFEST-2`: above the fixture's valid `MANIFEST-1` (`history()`'s WAL),
    `open` recovers the state at 18 (twice) and `create` says `DatabaseExists`; **alone with
    the WAL's data** (`MANIFEST-1` removed), `open` is `ManifestMissing`, `create`
    `DatabaseExists`, nothing changed (`newest_valid_manifest` finds none, `legacy_database`
    none, `holds_data` true from the WAL's frames); **alone without data** (an empty
    database: `<1>.sys`, a header-only segment), `open` is `NotADatabase`, nothing changed,
    and `create` removes the leftovers (the torn manifest among them) and bootstraps
    (`<1>.sys`, `MANIFEST-1`, `wal-1`). The new tests assert exactly this:
    `a_torn_manifest_whose_format_byte_is_0_is_a_torn_file` (log) and
    `…_through_the_engine`; `unknown_versions_are_unsupported_not_invalid` and
    `byte_level_rules_are_named` gain the torn byte-0 cases (lengths 8, 9, 12, 512, full);
    the table-row-1 tests seal the whole-file CRC for byte 0 (`testing::seal_manifest_crc`),
    so "0 with a valid CRC is `UnsupportedFormat { found: 0 }`" stays tested. Tests first:
    before the fix the three tests failed (`UnsupportedFormat { found: 0 }` at `open`).
  - **F6, sensitivity.** `a_covered_segment_of_another_format_is_not_read` (log: `plan` and
    `open`) and `…_through_the_engine` (every storage): components at 16, segments 1, 5, 9,
    13, 17; segments 1, 9 and 13 (13's successor starts at 17, the first record replayed)
    patched to 2–5, 7 and 1 open with the state at 18 and 2 records replayed; segment 17
    patched is refused. With `replay_bytes`' coverage skip removed (`if false && …`), both
    tests fail (`UnsupportedFormat` for segment 1); with the skip made strict (`<` for `<=`),
    both fail on segment 13. The code was restored after each run.
  - **F5.** The zero-tail cases resize the only segment to the test's segment size (512) and
    then patch its header; `SimVfs` does not prefer preallocation, so no fixture segment is
    preallocated (the engine helper's comment said it was).
  - **F8 renames.** `wal::tests::{format_2_header_layout → segment_header_layout,
    torn_format_2_headers → torn_segment_headers, a_manifestless_phase_25a_wal_is_refused_and_kept
    → a_manifestless_wal_of_an_older_payload_is_refused_and_kept}`,
    `manifest::tests::newest_valid_manifest_spans_both_formats →
    newest_valid_manifest_skips_only_torn_files`, log `recovery_v2`
    `create_writes_a_format_2_manifest_and_an_empty_system_file →
    create_writes_a_manifest_and_an_empty_system_file`, engine `recovery_v2`
    `a_payload_5_record_or_a_projection_change_under_a_v7_manifest_is_corruption →
    a_planted_projection_change_is_corruption_and_an_older_payload_unsupported`. None is
    named in `.config/nextest.toml` or `scripts/count-lines.sh`.
  - **ADRs.** Besides 0036's amendment (the rule stated precisely: 1–7 never a fallback,
    byte 0 CRC-first and why), 0018's Phase 29a manifest bullet said "any format byte but 8"
    on the magic alone and was corrected the same way. ADR-0029 has no sentence saying older
    databases are refused with `Unsupported` (its only `Unsupported` is the columnar test
    authority's for ordered indexes); its entry states the format refusal and that this one is
    unchanged. The entries are `###` headings at the end of each ADR, inside its last
    `Amendments` section (the ADR audit's), as asked.
  - **Verification** on a clean worktree of `678b77f` (the main checkout holds another
    agent's uncommitted `Column` work, which did not build at the time): `cargo fmt --all
    --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
    `scripts/check-disallowed.sh`: clean; `cargo nextest run --workspace --profile ci
    --no-fail-fast`: 1 271/1 272, the failure `facets
    filtered_counts_over_an_index_built_online::lsm` (3.7 s under load; it passed 9 runs of 9
    alone). `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`: clean; release
    clippy: clean; loom: 2 + 7 + 40 passed. `cargo nextest run --workspace --no-fail-fast -E
    'package(rizzdb-log) | binary(recovery_v2) | binary(crash_loop)'`: 319/322; the three
    failures are `crash_loop`'s `async_crash_loops_recover_a_prefix_on_lsm_storage`,
    `async_crash_loops_recover_a_prefix_with_preallocated_segments` and
    `crash_loop_recovers_every_time_with_lsm`, **not caused by these fixes**: the first
    ("pinned seed 195 lost an Async suffix", `async_lost: 0`) fails as well with F2's line
    disabled, passes at `39e297d` and `1cbb8ea` and fails from `9867e73` (item 5, `Chunk.shadows`
    removed) on (bisected on `39e297d`, `1cbb8ea`, `9867e73`, `503c3b3`, `b3699c1`). All three
    are path-coverage asserts of pinned seeds, not state mismatches: the other two say
    "pinned seed 63 lost an Async suffix" and "the A + 1 path ran". For the coordinator. `scripts/crash-campaign.sh 2950`, `summary.txt`:

    ```text
    crash campaign: seeds 2950-2999 x storage {reference lsm column} x async {0 50} %, --rows 300 --iterations 2, backups on, per-run limit 600 s
    binary: rizzdb-experiment, profile release-checked, commit 678b77fe44e437eeedd6d803e17e5ec0fcc388e0
    status: complete
    runs: 300, passed: 300, failed: 0, elapsed: 889 s
    ```

    `count-lines.sh` at `678b77f`: production 56 695, support 2 821, test 68 699;
    `rizzdb-log` production 8 051, support 1 147, test 12 725 (F2 adds three production lines).

- **2026-11-26, item 5 review fix (`DeltaRoot::heap_bytes`).** The chunk term charged two bit
  arrays per chunk (`16 * words`: `put` and the removed `shadows`); it now charges the one
  (`8 * words`), so the figure is exact for the structures it names and the doc comment lists
  each term. New unit test `view::tests::heap_bytes_is_exact_for_small_shapes` pins the figure
  for an empty generation, one entry, one full chunk and a second chunk (64 entries per chunk,
  five columns). `RowSet::insert` returns `()` (its one caller, `DeltaWriter::push`, discards
  the result since `9867e73`; no test used it). Since `9867e73` an empty generation reports 0
  bytes (it reported 8 before: the prefix's one word), so the budget-freeze gate
  `active_bytes > 0` is false for an empty active memtable; harmless, 8 bytes could never be
  the largest memtable above half the write buffer. The chunk-term change moves the
  tiny-settings flush points again (the crash-loop re-pin below is made on this tree).

- **2026-11-26, item 10, part B continued: three more shapes; F accepted.** Commits `49866aa`
  (`batch.rs`: checked `new`/`typed`, the accessors, `raw_parts_mut`, `assert_parts`,
  `debug_assert_parts`, `ColumnVec::push_value`, unit tests; the fields still `pub` so the
  commit builds) and `625b9cf` (fields private, the access sites, the lint rule). Decision
  rule (the coordinator's contract clarification, replacing the 5-run median): 101-run ABBA
  sets under `nice -n -20`, before = the `b3699c1` binary, two sets of the shape and one A/A
  control in the same session; accept if the median paired after/before ratio is ≤ 1.03 for
  Q2 and Q3 in both sets. Command per run as above (`eshop-analytics --dir D --lines 1000000
  --reuse`, its "warm median of 5"); cells are min/median/max (ms), then median difference and
  median paired ratio; load is the 1-minute average before each set.
  - **Shapes.** *Closure* (`append_with`, earlier entry): not accepted. *Guard*
    (`parts_mut() -> ColumnParts`, the check in `Drop`, skipped while panicking): not accepted.
    *R*: `raw_parts_mut()` once at the top of the four decoders, their pre-part-B bodies with
    `data`/`validity` for `out.data`/`out.validity`, `assert_parts()` (every build) on every
    return path: not accepted (Q3 1.036 in set 1). *F*: R with `debug_assert_parts()` (empty in
    release) in the decoders: accepted. `Column::from_parts` was removed: decoders build
    through `raw_parts_mut`, so no checked constructor for decoded parts is needed.
    `append_with` and `ColumnParts` are not in the code.

    | Set | Load | Q2 before | Q2 after | Q2 Δ, paired | Q3 before | Q3 after | Q3 Δ, paired |
    | --- | --- | --- | --- | --- | --- | --- | --- |
    | guard 1 | 8.6 | 9.64/18.89/41.07 | 12.86/21.69/33.79 | +14.8 %, 1.113 | 8.18/15.93/27.80 | 7.11/15.76/31.47 | −1.1 %, 1.028 |
    | A/A (guard session) | 10.7 | 8.62/19.34/36.62 | 10.46/20.30/42.11 | +4.9 %, 1.020 | 7.57/17.69/29.21 | 8.80/17.35/38.68 | −1.9 %, 0.980 |
    | guard 2 | 10.6 | 8.64/19.38/40.93 | 9.53/22.20/42.17 | +14.6 %, 1.157 | 7.79/16.14/38.94 | 6.67/16.98/34.30 | +5.2 %, 1.018 |
    | R 1 | 3.4 | 8.89/11.47/23.80 | 9.71/12.10/49.34 | +5.5 %, 1.028 | 7.03/9.47/25.32 | 7.32/9.68/44.04 | +2.1 %, 1.036 |
    | A/A (R session) | 4.2 | 8.86/12.11/25.29 | 8.26/11.16/25.20 | −7.8 %, 1.010 | 7.12/9.93/20.51 | 7.06/9.65/26.18 | −2.7 %, 0.955 |
    | R 2 | 7.8 | 8.98/14.36/27.85 | 9.11/14.38/37.82 | +0.2 %, 1.022 | 6.43/12.04/27.34 | 6.34/11.19/30.94 | −7.1 %, 1.023 |
    | F (tree with foreign changes) | 18.2 | 7.19/12.08/22.82 | 7.44/12.69/52.20 | +5.1 %, 1.013 | 5.47/7.82/25.96 | 5.74/8.33/25.45 | +6.5 %, 1.004 |
    | A/A | 19.3 | 7.22/9.77/16.37 | 7.38/9.80/20.98 | +0.3 %, 1.011 | 5.86/7.36/11.99 | 5.78/7.39/13.02 | +0.4 %, 1.016 |
    | F clean 1 | 14.1 | 7.31/10.19/32.43 | 7.33/10.39/25.30 | +2.0 %, 1.013 | 5.85/7.82/28.27 | 5.83/7.75/16.64 | −0.9 %, 1.016 |
    | A/A (F clean session) | 15.7 | 7.33/10.02/26.69 | 7.45/9.78/23.73 | −2.3 %, 0.989 | 5.60/7.82/18.70 | 6.05/7.63/21.01 | −2.4 %, 0.987 |
    | F clean 2 | 12.9 | 7.23/9.66/18.59 | 7.27/10.07/15.62 | +4.2 %, 1.023 | 5.60/7.54/17.46 | 5.51/7.60/11.69 | +0.8 %, 1.025 |

  - **Loads and the binaries.** No window below 4 came in the 30 minutes before the guard sets
    (8–17); R's first set started at 3.4 and the load rose to 17 during the session; F ran at
    13–19. The R and first F binaries were built in the shared checkout while another agent's
    uncommitted item-7 changes were in it (since committed as `ed11e90`: the `rizzdb-lsm` test
    hooks gated); "F clean" is `b3699c1` plus exactly the F diff, built in a scratch copy, and
    is the figure the decision rests on (both sets ≤ 1.03 for Q2 and Q3). R's Q3 1.036 is
    within its session's control spread (A/A Q3 0.955), but the rule is strict, so F.
  - **What F means.** In release builds the column decoders are trusted as before Phase 29a:
    their release code is the pre-part-B code by construction, and the raw accessor is confined
    to them by the lint (`raw_parts_mut` named only in `rizzdb-core/src/batch.rs` and
    `rizzdb-lsm/src/encoding.rs`, test code exempt; fixture `tests/fixtures/raw_parts/uses.rs`,
    6 lines flagged). Debug builds (every test) check each decoder's column on every return.
    Everywhere else the invariant holds in every build: the fields are private, `typed` and
    `new` check always, and `scan_costs::Out::clear` and the kernels test helper rebuild
    through `into_parts` and `typed`. `ColumnVec::push_value` is public API (accepted).
  - Access sites changed: `rizzdb-lsm` 25 (the four decoders, `push_value`, the writer's and
    `select`'s reads, `compact.rs`, `group.rs`, tests), `rizzdb-query` 21, `rizzdb-txn` 7,
    `rizzdb-bench` 4, `rizzdb-column` 1, `tests/model` 1. Tests: `typed_refuses_parts_of_different_lengths`,
    `new_refuses_parts_of_different_lengths`, `constructors_check_lengths_and_variants`,
    `raw_parts_mut_appends_to_both_parts`, `assert_parts_catches_a_length_mismatch`,
    `assert_parts_catches_another_variant`; `typed_refuses_data_of_another_physical_type` now
    runs in every build.
  - Checks (local only): on the working tree (F plus another agent's uncommitted work in
    `rizzdb-txn`/`rizzdb-query`), `cargo clippy --workspace --all-targets -- -D warnings` and
    `--release`, `check-disallowed.sh`, `--profile ci` 1 279/1 279, the full-profile
    differentials 44/44; on the exact tree of `625b9cf` (archived into a scratch directory):
    fmt, clippy, `check-disallowed.sh`. The commit-1 tree (`49866aa`) passed clippy and the
    `rizzdb-core` tests on its own. A `--profile ci` run of R under load 13 failed
    `eshop_paced_analytics_skips_above_its_capacity` (passed alone) and
    `a_failing_help_flush_is_retried_only_after_its_backoff` (`help_failures` 2, expected 3;
    alone 5 passes in 7): a timing race in the test, not a `Column` path; the F run passed it.
    The disk filled once (another agent's builds); the differentials ran after space returned.
  - `count-lines.sh` at `625b9cf`: production 56 826, support 2 821, test 68 772 (`rizzdb-core`
    production 3 365, `rizzdb-lsm` 8 235; includes the commits of other items since `b3699c1`).

- **2026-11-26, items 7–9 (the `testing` and `verify` features).** Commits `ed11e90` (item 7),
  `5f13872` (item 8, code), `dd21a4d` (item 9), `4774706` (item 8, the checks; after item 9,
  because the `cargo tree` rule cannot pass while the bench enables `testing` through a normal
  dependency). Review fixes of items 4–6 folded in on the way: `b5ad759`, `e509c7e`, `7459ebe`
  (review log).
  - **Cargo.** A self dev-dependency (`rizzdb-log = { path = ".", features = ["testing"] }`) is
    accepted by cargo 1.99.1 with `resolver = "3"` for each of the four crates and the bench
    (`Cargo.lock` lists the crate as its own dependency). Features: `rizzdb-log/testing`,
    `rizzdb-lsm/testing` (empty; its tests use no `rizzdb-log` test item), `rizzdb-txn/testing`
    (both), `rizzdb-query/testing` (`rizzdb-txn/testing`), `rizzdb-bench/verify` (`rizzdb-txn` and
    `rizzdb-query` `testing`). `loom` moved from `rizzdb-txn`'s `cfg(loom)` dev-dependencies to
    its `cfg(loom)` dependencies. Transitional states, each pushed and checked: after item 7
    `rizzdb-txn` enabled `rizzdb-log/testing` through its normal dependency (its `mod testing`
    and recovery's probe needed it); after item 8 code `rizzdb-bench` enabled `rizzdb-txn` and
    `rizzdb-query` `testing` the same way; item 9 removed both.
  - **Gated, `rizzdb-log`:** `mod testing` (both files), `mod state` (`DurableState`,
    `TableState`), `recovery::FullStateTarget` (struct and both impls), `PhaseProbe` (struct
    and impl), `DurableConfig.phase_probe`, the probe fields of `WalWriter` and `Checkpointer`
    with `WalWriter::with_probe`, `Checkpointer::{set_probe, take_probe, probe, vfs}`; as a
    consequence (no other caller) `probe::mark`, `CatalogLifecycle::len`. Call sites: cfg
    blocks naming `PhaseProbe`, and `#[inline] WalWriter::mark` (empty without the feature).
    **Signatures:** so that no public function differs by feature, the probe parameter is
    removed in both builds from `WalWriter::create`, `WalWriter::create_with`,
    `Checkpointer::recovered`, `RecoveryPlan::checkpointer` and `checkpoint::bootstrap` (every
    caller but `Durable::create` and `recover_full_state` passed `None`); a probe is set with
    the gated setters, and `Durable::create` marks `Phase::Create` itself before `bootstrap`
    (the same order as before). 91 call sites lost a `None` argument.
  - **Gated, `rizzdb-lsm`:** `FETCH_SEARCH`/`set_fetch_search`, `ROWS_MATERIALIZED`/
    `rows_materialized`; call sites through `#[inline] fetch_search()` (returns `Auto` without
    the feature) and `count_row_materialized()` (a no-op).
  - **Gated, `rizzdb-txn`:** `TestHooks`, `EngineConfig.test` (and its `Debug` field), `mod
    testing`, `mod columnar` and its branches in `open.rs` (cfg blocks) and `ddl.rs` (a private
    `columnar_test_table`, `false` without the feature), `RefAuthority::with_apply_checks`
    (open.rs calls it through a private `with_apply_checks`), the fields, initializers and
    setters `checkpoint_hook`/`set_checkpoint_hook`, `build_hook`/`set_build_hook`,
    `create_index_hook`/`set_create_index_hook`, `backup_hook`/`set_backup_hook`,
    `capture_probe`/`set_capture_probe` (with `CaptureProbeCell`), `install_hook`/
    `set_install_hook`/`set_lsm_install_hook`, `flush_hook`/`set_flush_hook`/
    `set_lsm_flush_hook` (with `InstallHook`), `prune_hook`/`set_index_prune_hook` (with
    `PruneHook`); `TableProbe::latest` (trait method and both impls), `TableProbe::sink_calls`,
    `SinkCalls`, `Engine::sink_calls`, `latest_rows`; `check_bitmap_index_fresh`;
    `create_ordered_index_empty`, the `empty` branches of `ordered_index_section` and
    `ApplySink::sequence_allocated` (trait method and impls); the merge-all oracle (`mod
    merge_all`, `MergeAllScan`, `MERGE_ALL`, `with_merge_all`, `merge_all_forced`,
    `LsmColumnScan::merge_all`, `with_merge_all_scan` and its branch in `lsm.rs`); `INJECT`
    (both thread-locals; `InjectGuard::set`, `injection_point` are empty without it); the
    `ReadFaults::wrap` sites (a private `with_read_faults` in `open.rs`) and the
    `FacetCaptureHook` site in `facets.rs` as cfg blocks. **Interpretations:** the reference
    authority's `applies`/`schema_changes` counters are gated with `sink_calls` (their only
    reader; probe state). Crate-private items whose only callers are gated are gated with them
    (else `dead_code` under `-D warnings`): `EngineSource`, `capture_header`, `WriterImage`,
    `IndexWriter::image_at`, `exact_root_codes`, `index_file::write_index_file`,
    `colscan::zone_of`, `INJECTED_PANIC`. `swap_version`'s dead-code allowance became
    `cfg_attr(not(all(test, loom)), …)`: the self dev-dependency builds the plain library under
    `--cfg loom`, where no loom model calls it.
  - **Accessors** (`pub`, on `EngineConfig`, the production default without the feature):
    `test_work_batch` (`locks::WORK_BOUND`), `test_conflict_prune_batch`
    (`conflict::PRUNE_BATCH`), `test_break_uniqueness` (`false`), `test_inject_rep_panic`
    (`None`), `test_inject_authority_panic` (`None`), `test_max_index_codes` (`u32::MAX − 1`),
    `test_load_representations` (`true`). `columnar_tables`, `read_faults` and `facet_capture`
    have none: they name `testing` types or the gated authority, and their reads are cfg
    blocks. `rizzdb-memory` reads `test_work_batch()`.
  - **Gated, `rizzdb-query`:** `GROUP_KEY_VALUES`, `KERNEL_ROWS`, `group_key_values`,
    `kernel_rows` (and their re-export); `count_group_keys`/`count_kernel_rows` are no-ops
    without the feature.
  - **Environment switches:** `RIZZDB_STORAGE` and `RIZZDB_LSM_TINY` are read on
    `cfg!(feature = "testing")` instead of `cfg!(debug_assertions)`; docs, README and `ci.yml`
    say so. `rizzdb_txn::BUILT_WITH_TESTING = cfg!(feature = "testing")`.
  - **Doc links** from production docs to gated items are plain code spans (`recovery.rs`,
    `checkpoint.rs`, `meta.rs`, `lib.rs` of `rizzdb-log`; `backup.rs`, `checkpoint_capture.rs`,
    `colscan.rs` of `rizzdb-txn`; `kernels.rs`; the bench's `DropColumnSide`); one link that
    resolved only through a gated import names its path (`table.rs`, `WORK_BOUND`).
  - **Item 9.** Without `verify`: `correctness`, `crash`, `scan-costs`, `drop-column` print
    `<run>: needs the verify feature (cargo build --features verify)` and exit 2 (checked for
    `correctness`); modules `crash` and `scan_costs` and the functions `drop_column`,
    `rewrite_settled` are compiled out. The shadow validator of `latency` (`latency_with`),
    `commit-disk`, `v2`, `v3` and the `workload` driver goes through `validation::Validator`,
    a no-op without `verify`; those four subcommands and `rizzdb-memory --workload` print
    `validation: skipped (no verify feature)` (with `verify`: `validation: shadow validator
    (verify feature)`). **Interpretation:** `rizzdb-memory`'s mode without a subcommand (V4)
    attaches no validator; the one that does is `--workload` (`workload::run`), so that mode
    prints the line. `recovery.rs` holds `recovery_times` and `recovery_loaded_vs_rebuilt`
    (moved unchanged from `crash.rs` but for the config of the rebuilt arm);
    `LoadedRecovery.rebuilt` and `.ratio` exist only with `verify` (struct fields may differ),
    and `main` prints the verdict line only then. Every run of both binaries prints
    `testing: on|off`, `storage default: …` and `lsm default: …` first
    (`rizzdb_bench::build_header`). No left-column subcommand needed a `testing` item beyond the
    validator and `recovery`'s rebuilt arm. `gce-startup.sh`: `VBIN` and a second build
    (`CARGO_TARGET_DIR=target/verify … --features verify`); the seven `recovery` and
    `correctness` lines of all suites use `$VBIN`; nothing else changed. `crash-campaign.sh`
    builds with `--features verify` (header comment and failure line too).
  - **Checks added:** `cargo clippy --workspace --lib --bins -- -D warnings` (AGENTS.md,
    process document, `ci.yml` `fast` and `full`); `check-disallowed.sh` rules with fixtures
    `tests/fixtures/testing/tree.txt` (3 lines) and `gates.rs` (6 lines); full tier: `cargo doc
    … --all-features` and `scripts/check-bench-plain.sh` (11 commands: `commit-disk` plain and
    `--preallocate`, `eshop`, `eshop --rate`, `eshop-analytics --csv`, `latency` reference and
    lsm `--representations index`, `recovery` lsm and column, `rizzdb-memory larger-than-memory`
    lsm and column; about 2 minutes; its own target directory `target/bench-plain`, since a
    test build writes `rizzdb-experiment` with `verify` into `target/debug`). Tests first: the
    fixtures were written before the rules; both rules were mutation-checked (the `cfg`
    removed from `rizzdb-txn`'s `pub mod testing`; `testing` enabled on the bench's
    `rizzdb-query` dependency): each fails as intended.
  - **Test counts** (`cargo nextest list --workspace`): 1 334 before item 7 (on a tree with
    another agent's uncommitted `Column` work), 1 335 after items 7, 8 and 9 (the one more is
    `rizzdb-column view::tests::heap_bytes_is_exact_for_small_shapes`, the other agent's); no
    test disappeared (diffed by name). Loom (AGENTS.md command, `-D warnings`): 2 + 7 + 40
    passed after item 7 and after item 8, no warning.
  - **Verification (local checks only).** Before each push: fmt, `clippy --all-targets`,
    `check-disallowed.sh`, `--profile ci --no-fail-fast` (1 278/1 279 in each of four runs; the
    failure every time `eshop_paced_analytics_skips_above_its_capacity`, which passed alone each
    time, host load 10–13), from item 8 the `--lib --bins` clippy, `check-scripts.sh` for
    item 9 (ok, shellcheck on 10 scripts). After the items: release clippy clean; both
    documentation builds clean; `cargo nextest run -p rizzdb-bench -E 'not binary(crash_loop)'`
    43/44 (the same load-sensitive test); `scripts/check-bench-plain.sh` ok;
    `CRASH_CAMPAIGN_SEEDS=1 scripts/crash-campaign.sh 3000`: 6/6 passed (verify build).
    `RIZZDB_LSM_TINY=1`, `RIZZDB_STORAGE=column` and doctests were not run (the batch's done gate).
  - `count-lines.sh` at `4774706`: production 57 169 (+343 against 56 826 at `625b9cf`),
    support 2 821, test 68 777; per crate production `rizzdb-log` 8 087 (cfg lines offset the
    removed parameters), `rizzdb-lsm` 8 235, `rizzdb-txn` 21 952, `rizzdb-query` 2 592,
    `rizzdb-bench` 11 895. The support list still names the gated files (`testing.rs`,
    `testing/full_state.rs`, `state.rs`, `rizzdb-txn/src/testing.rs`, `columnar.rs`,
    `lsm/colscan/merge_all.rs`); no classification changed. Items 7–9 together are within the
    800-line cut rule.
  - **For the coordinator: found test-only, in neither column, not gated** (each public, doc
    or name says tests or "test only"; production callers not proven absent for all):
    `rizzdb-log` `Phase` (the probe's value type), `Checkpointer::{deferred_orphans, stranded,
    known_manifests, lease_remaining}`; `rizzdb-lsm` `FetchSearch` (the hook's argument type),
    `recomputed_meta` (group.rs), `RunHandle::chunk_offset`;
    `rizzdb-column` `visible_at` (delta.rs); `rizzdb-txn` the hook types `BackupPoint`,
    `BackupHook`, `CaptureProbe`, `CheckpointHook` (the call sites build `None` of them without
    the feature), `EngineInner::{current_manifest, close_manifest_log, checkpoint_capture_steps,
    conflict_table_len, table_last_mutation, rep_applied, index_dirty_rows, index_build_state}`,
    `SnapshotRegistry::pin_count`, the maintenance `task_count`, `SyncReps`' `inject` field
    (fed `None` by the accessor), `RefAuthority.apply_checks` (always `true` without the
    feature); `LsmConfig`'s `memtable_bytes` and `block_cache` (documented with tests).
  - Interpretation of the commit trailer: the commits end with the session's attribution lines
    as given by the environment (`Co-Authored-By: Claude Opus 5.5`), not the brief's
    `Claude Fable 5.2`.

- **2026-11-26, item 5: crash-loop seeds re-pinned (`crash_loop.rs`).** Three slow-tier
  tests failed from `9867e73` on (pass at `1cbb8ea`; the coordinator's bisect):
  `async_crash_loops_recover_a_prefix_on_lsm_storage` ("pinned seed 195 lost an Async
  suffix"), `async_crash_loops_recover_a_prefix_with_preallocated_segments` ("pinned seed 63
  ...") and `crash_loop_recovers_every_time_with_lsm` ("the A + 1 path ran", seed 981). Every
  recovery succeeded; only path-coverage asserts of pinned seeds failed. **Cause:** `9867e73`
  removed `8 * shadow_prefix.len()` from `DeltaRoot::heap_bytes`, the write-buffer figure that
  tiny-settings memtables flush on, so flushes and compactions land elsewhere and the halts of
  the pinned seeds hit other operations. Evidence, `rizzdb-experiment crash` (`release-checked`,
  the tests' arguments, `--no-backups`) on worktrees of `1cbb8ea` (before), `9867e73` (after)
  and `9867e73` with the term restored (`+ 8 * (self.len / ce + 1)`):

  | Seed (test) | Before: flushes, compactions, outcome | After | Term restored |
  | --- | --- | --- | --- |
  | 195 (async LSM) | 448, 221; lost 2, torn 1 | 263, 142; lost 0, torn 0 | = before |
  | 63 (preallocated LSM) | 238, 153; lost 1, torn 1 | 237, 153; lost 0, torn 0 | = before |
  | 981 (LSM loop) | 1 095, 777; `A + 1` 1 | 930, 586; `A + 1` 0 | = before |

  With the term restored the three tests pass on `9867e73` (debug, one run). Flush or
  compaction counts differ between before and after for 389 of seeds 0–500 (async LSM), 185 of
  0–230 (preallocated) and 35 of 960–1009 (LSM loop). The review fix `a302a21` (one bit array
  per chunk, above) moves them again, so the seeds are chosen on that tree.
  **Reachability** (seeds with the path; before = `1cbb8ea`, after = `9867e73` up to 259 and
  `70f60b7` above for the async LSM row, 129 and above for the preallocated row; fixed =
  `a302a21`):

  | Loop, seeds | Path | Before | After | Fixed |
  | --- | --- | --- | --- | --- |
  | async LSM, 0–500 | `async_lost > 0` | 221 | 219 | 235 |
  | | torn group | 1 | 0 | 2 |
  | | `A + 1` | 2 | 1 | 1 |
  | | `at_acknowledged ≥ 1` | 465 | 473 | 472 |
  | preallocated LSM, 0–230 | `async_lost > 0` | 90 | 83 | 92 |
  | | torn group | 1 | 2 | 1 |
  | | `A + 1` | 3 | 1 | 0 |
  | LSM loop (5 000 rows, 8 iterations), 960–1009 | `A + 1` | 2 | 1 | 1 |
  | | `at_acknowledged ≥ 1` | 50 | 50 | 50 |
  | LSM loop (300 rows, 8 iterations, sync only), 0–66 and 150–218 | `A + 1` (of 1 088 iterations) | 3 | – | 5 |
  | | a commit in flight at the halt (iterations) | 126 | – | 132 |

  The rare paths stay rare and reachable (a torn group in about 1 of 250–400 seeds, `A + 1`
  in about 1 of 200–350 iterations); the counts are too small to tell the trees apart. At
  `70f60b7` 195 and 63 give the same counts as at `9867e73`. **New seeds** (fixed tree,
  every assertion of the test): `SEED_LSM` 981 → 1001 (the first from 981; 1001 gives the
  same counts on all three trees), `PIN_LSM` 195 → 238 (the first from 195; of 0–800 only 192
  and 238 tear a group), `PIN_LSM_PREALLOCATED` 63 → 98 (the first from 0 and from 63). Each
  test passed 3 times with its new seed in the default, `RIZZDB_LSM_TINY=1` and
  `RIZZDB_STORAGE=column` configurations (the tests set their storage and LSM settings
  explicitly); the whole `crash_loop` binary passed 10/10 on `e292bc3` with the new seeds. No
  assertion changed.

- **2026-11-26, item 8 follow-up: the test-only items in neither column (coordinator's
  classification).** Commit `3b39528`. Rule: gated if no caller in production code and none
  in the plain build of `rizzdb-bench`; checked by grep and by `cargo clippy --workspace --lib
  --bins -- -D warnings` after gating.

  | Item | Result | Caller that keeps it / note |
  | --- | --- | --- |
  | `BackupPoint`, `BackupHook` (txn) | Gated | `backup`'s hook closure and its three call points are cfg statements |
  | `CaptureProbe`, `CheckpointHook` (txn) | Gated | probe calls and the hook closure are cfg statements; `before_read` is `None` without the feature |
  | `EngineInner::close_manifest_log` | Gated | |
  | `SyncReps` `inject` | Gated | `SyncReps::new` keeps its parameter (crate-private), unused without the feature |
  | `RefAuthority.apply_checks` | Gated | the debug record-rule check is always on without the feature |
  | `LsmConfig.block_cache` | Gated | read through the new `LsmConfig::block_cache_enabled` (`true` without the feature); `cache_bytes` uses it |
  | `LsmConfig.memtable_bytes` | **Stays** | `LsmConfig::tiny()` sets it, and the plain bench's `--lsm tiny` (`main.rs`, `set_bench_lsm`) uses `tiny()`; `LsmConfig::memtable_bytes()` reads it in production (`lsm.rs`, `storage.rs`, `recovery.rs`) |
  | `Phase` (log) | Gated | with it `WalWriter::mark` (its two call sites are cfg statements) and `rizzdb-txn` recovery's `mark` closure |
  | `FetchSearch` (lsm) | **Stays** | the production fetch path matches on it (`run.rs`, `fetch_search()` returns `Auto` without the feature); only `set_fetch_search` is gated (item 7) |
  | `current_manifest`, `checkpoint_capture_steps`, `conflict_table_len`, `table_last_mutation`, `rep_applied`, `index_dirty_rows` | Gated | |
  | `index_build_state` | **Stays** | `rizzdb-bench/src/ltm.rs` (`larger-than-memory --ordered`, a `suite_p2` command of the plain build, in `check-bench-plain.sh`) |
  | `pin_count` (`EngineInner` and `SnapshotRegistry`), `task_count` | Gated | |
  | `Checkpointer::{deferred_orphans, stranded, known_manifests, lease_remaining}` | Gated | |
  | `recomputed_meta`, `RunHandle::chunk_offset` (lsm) | Gated | |
  | `DeltaStore::visible_at` (column) | Gated | `rizzdb-column` gets a `testing` feature (self dev-dependency); `rizzdb-txn/testing` enables it (the loom read-guard model calls it) |
  | Cascade (`dead_code` or a gated callee) | Gated | `ConflictTable::len`, the `capture_steps` field and its store, `use_up_file_id_lease` (calls `lease_remaining`), imports of `lock_manifest` (accessors) and `Phase` (txn recovery) |

  Checks on the tree of `3b39528` (with another agent's uncommitted `crash_loop.rs`): fmt;
  clippy all targets, `--lib --bins` and `--release` all targets clean; both documentation
  builds clean; `check-disallowed.sh` ok; loom 2 + 7 + 40 passed (the 43 loom models by name:
  2 `build::loom_flag`, 5 catalog, 2 close, 2 handover, 4 index, 1 keylog, 2 `loom_read_guard`,
  12 `lsm::publish`, 3 pipeline, 2 registry, 2 storage, 2 synchronous, 2 txn, 2 view; the other
  6 are `rizzdb-lsm` `bloom::` tests the `loom` name filter also selects, which explains the
  earlier "49"); `cargo nextest list` 1 335, no name lost; `--profile ci` 1 278/1 279 (again
  `eshop_paced_analytics_skips_above_its_capacity`, passed alone); `check-bench-plain.sh` ok
  (11 commands). `count-lines.sh`: production 57 225 (+56), support 2 821, test 68 777
  (`rizzdb-txn` 22 003, `rizzdb-log` 8 089, `rizzdb-lsm` 8 237, `rizzdb-column` 1 044).

## Review log

Spec review, round 1 (fresh agent, 2026-11-26): 3 blocking, 13 major, 6 minor. The reviewer
walked every directory content against today's code; its table is the basis of the spec's
segment classification.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 1, 1 (blocking) | The WAL rule "torn empty stays torn" for other formats weakened two refusals: a header-only older or newer segment under a manifest (`read_wal`, `replay_bytes` refuse it today) and an empty newer segment in a manifest-less directory (`segment_holds_data` keeps it today) | Fixed: a CRC-valid older header and any newer header are `UnsupportedFormat` and hold data whatever follows; only an invalid header takes the torn-or-corrupt path; the 16-byte area for byte 7 = 1 stays |
| spec | round 1, 2 (blocking) | `plausible_frame`'s payload-byte filter was unspecified; a strict filter would let `create` delete a segment of older-payload frames | Fixed: no filter on the payload format; the check runs after the CRC; a manifest-less table row |
| spec | round 1, 3 (major) | "Nothing was changed" is false for payloads and later segments (met after the lease extension) | Fixed: `replay_bytes` checks every segment's header before any write; the payload case says the manifest may differ |
| spec | round 1, 4 (major) | The table test's `create` half tested nothing under a manifest; manifest-less cases were lost | Fixed: manifest-less rows per kind |
| spec | round 1, 5 (blocking) | The line count excluded gated files, so gating alone met criterion 7 | Fixed: a path list of support files fixed at item 1; the baseline uses the same classification |
| spec | round 1, 6 (blocking) | Gating `TableProbe` and all `lsm_*` wrappers pushed the headline measurements into the test build | Fixed: statistics, manual maintenance actions and the debug cross-check stay in production; hook setters and oracle-only methods are gated; each subcommand's side is in the spec |
| spec | round 1, 7 (major) | "No signature differs by feature" had counter-examples (`Table::new`'s bound, `EngineConfig.test`, hook type aliases) | Fixed: the rule is about public function signatures; struct fields may differ; literals use `..Default::default()`; `TableProbe` stays, so `Table::new` is unchanged |
| spec | round 1, 8 (major) | Hook-only code missing from the table (`columnar.rs`, `with_apply_checks`); `SimVfs`, `CheckedVfs` unclassified; `config.test` read before an engine exists | Fixed: each classified; accessors on `EngineConfig`; item 8 re-estimated |
| spec | round 1, 9 (major) | Entry-level `Unsupported` of a format 8 manifest cannot be `UnsupportedFormat`; removing `REP_RETIRED_PROJECTION` changes an outcome; where `decode` lives | Fixed: `Error::Unsupported` kept for entry-level cases; the constant stays (out of scope); `ManifestV2::decode` |
| spec | round 1, 10 (major) | Moving the `ApplySink` row to P4 narrows exit criterion 3 (the triage rows extend the plan's list): a stop-and-ask | Fixed without moving it: the pairs are two states, documented on the trait, the finding closed in 29a as "not a duplicate". Row 85 withdraws row 83 |
| spec | round 1, 11 (major) | Promoting `load_representations` (destructive) and `work_batch` (ADR-0019's bound) to public configuration | Fixed: no promotion |
| spec | round 1, 12 (major) | `Column`: about 90 sites, hot-loop appends, `new`/`typed` unchecked, estimate off | Fixed: `append_with`, checked constructors, a before/after figure with a 3 % stop, +150 / +80 |
| spec | round 1, 13 (major) | `Bands::from_decoded` cannot apply the typed rules | Fixed: type-free rules named; the typed check stays in `IndexDef::validate` |
| spec | round 1, 14–15 (major, minor) | The documentation build without features breaks on links to gated items; `cargo tree` includes dev edges | Fixed: documentation in both configurations; `-e features,no-dev` as a lint rule |
| spec | round 1, 16–17 (major, minor) | How the bench tests get `verify`; `cfg(any(test, …))` hides items from integration tests | Fixed: self dev-dependencies with the feature; `cfg(feature = "testing")` only |
| spec | round 1, 18 (minor) | Environment switches: where read, release test builds | Fixed: stated |
| spec | round 1, 19 (minor) | Duplicate trait methods cannot keep "the same names and bodies" | Fixed: duplicates collapse to one inherent method |
| spec | round 1, 20 (minor) | A typed `index_writer` accessor on `SyncWriter` would point against `rizzdb-index`'s dependency direction | Fixed: `as_any_mut` is 29b's (still Phase 29) |
| spec | round 1, 21 (minor) | `Reader::scan` is used by a test as its oracle; `shadow_prefix` changes a heap-bytes figure | Fixed: `scan` stays; the accounting change is named |
| spec | round 1, 22 (minor) | Rows 82–83 not yet in the log; no `refs/` statement; ADR amendments | Rows are committed; "References: none" stated; ADR-0036 and ADR-0018 amended in item 2 |

Spec review, round 2 (a second fresh agent, 2026-11-26): "approvable with listed fixes"; 1
blocking rule fix, 6 major, 8 minor. All fixed in the spec; no third round (the process
allows two), and no finding left a design question open.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 2, 1 (blocking) | A header-only P0 segment (byte 7 = 1) under a current manifest is refused today (`replay_bytes`, `WalReader::read_next`) and was a torn tail under the round-2 draft | Fixed: a P0 class, `UnsupportedFormat { found: 1 }`, never torn; a table row |
| spec | round 2, 2 (major) | The tests table promised `UnsupportedFormat` for WAL `found` 0 and 1, which the classification makes invalid | Fixed: header rows use 2–5, 7, 255; separate rows for 1 and 0 |
| spec | round 2, 3 (major) | `replay_bytes` does not check newer headers today; `newer_segment_format` needs a valid CRC | Fixed: the classifier runs on every segment to be read; the newer row requires a valid CRC; `current_seen` goes |
| spec | round 2, 4 (major) | `recovery`'s verdict is a ratio whose rebuilt arm needs a hook; both functions live in `crash.rs` | Fixed: the functions get their own module; the plain build prints the loaded arm, the `verify` build the ratio |
| spec | round 2, 5 (major) | `latency`, `commit-disk`, `v2`, `v3`, `rizzdb-memory` attach `ShadowValidator` inside the commit section; `drop-column`'s check uses `testing` | Fixed: listed; the plain build runs without the validator and says so; the close measurement runs `latency` and `commit-disk` in both builds (to Phase 30b's spec); `drop-column` needs `verify` |
| spec | round 2, 6 (major) | `ApplySink::sequence_allocated` has a production caller through `create_ordered_index_empty` | Fixed: that function and its `empty` branch are gated |
| spec | round 2, 7 (major) | Hooks outside the named categories (`capture_probe`, `LsmAuthority`'s hooks, `prune_hook`, `sink_calls`, `ReadFaults::wrap` sites, `PhaseProbe`) | Fixed: each classified; the catch-all covers any test-only public item |
| spec | round 2, 8 (minor) | Wrapper names that do not exist | Fixed: the real `lsm_*` names |
| spec | round 2, 9 (minor) | `decode_record` has no file name to report | Fixed: the reader checks the payload byte at both decode sites |
| spec | round 2, 10–11 (minor) | Classifier against name checks; "before any WAL read" | Fixed: the classifier runs first; "without replaying" |
| spec | round 2, 12–13 (minor) | `gce-startup.sh` needs more than one edit; criterion 5 tested by one smoke run | Fixed: the edits are listed; `scripts/check-bench-plain.sh` |
| spec | round 2, 14–15 (minor) | Environment switches in the `verify` release binary; the inline-test detection rule | Fixed: stated; the rule is pinned |

- **2026-11-26, contract clarification (coordinator).** The classification table's "invalid"
  row said "the 28-byte header area"; round 1's resolution keeps today's `torn_header` area
  (16 bytes when byte 7 is 1, else 28). The implementer kept today's rule, which is the only
  reading under which no refusal weakens (a magic-less segment with byte 7 = 1 and non-zero
  bytes only in 16..28 stays refused). Confirmed; the spec's row now says so. No behaviour
  differs from what was implemented.

- **2026-11-26, coordinator's answers on items 4–6.**
  - `DeltaRoot::heap_bytes` still counts 16 bytes per bitmap word where one of the two bit
    arrays is gone (8 bytes per 64 entries too many). **Kept:** correcting it changes the
    write-buffer figure that triggers flushes, a behaviour change this phase does not make.
    Suggestion-box entry.
  - `LsmAuthority` is `#[doc(hidden)] pub` inside its private module because the public
    `TableProbe::lsm()` returns it. **Accepted:** it cannot be named outside the crate, and
    `LsmProbe` was `#[doc(hidden)] pub` for the same reason.
  - The documentation build fails in `rizzdb-log/src/wal.rs` since `b58991f` (two public items
    link to private ones). **To be fixed with the review fixes of items 2–3;** the batch's
    done gate includes the documentation build.

`ultra` review of items 2–3 (fresh agent, 2026-11-26, range `63c28dd..39e297d`). **How it ran:**
the `/code-review` skill was invoked at `max`, but its forked run made a single pass without
reviewer subagents; the reviewer therefore compared old and new code function by function by
hand (`wal`, `manifest`, `checkpoint`, `recovery`, `codec`) and ran 17 mutations in a worktree
of its own, each of which a table or unit test caught. Verdict: **no blocking finding; no
input that the old code refused or kept is accepted, treated as torn or deleted by `create`.**
1 major, 5 minor, 3 nits. Its table of every behaviour difference (input, old, new, class) is
the basis of the resolutions below.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| 3 | review, `ultra`, 1 (major) | The documentation build fails on `rizzdb-log`: two public items link to private ones (`SEGMENT_FORMAT` → `segment_format_error`, `SegmentHeader::parse` → `classify`) | Fixed in `22c7fe2`: both names in plain backticks; `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passes |
| 2 | review, `ultra`, 2 (minor) | The stricter manifest rule made a database unopenable for a file that is the magic's first bytes followed by zeros (bytes 5 and 6 of the magic are zero, so the prefix matches with byte 7 = 0); the spec's "a tear cannot produce it" did not cover this | **Contract change:** byte 7 = 0 keeps the CRC-first rule (torn unless CRC-valid). Spec and ADR-0036's amendment changed; a test row added. The reviewer rated it minor because `SimVfs` tears by sector; the coordinator treats it as a liveness defect of the new rule and fixes it. Fixed in `1dc305d` (`decode_outcome` checks the whole-file CRC first for byte 7 = 0; tests first, see the implementation note) |
| 2, 3 | review, `ultra`, 3 (minor) | Doc comments of `plan`, `Engine::open` and `holds_data` describe the old places and omit the new error | Fixed in `22c7fe2`: `plan` (classifies every segment it will read through `replay_bytes`; `UnsupportedFormat` for WAL segments under `# Errors`), `Engine::open` (`UnsupportedFormat` for a manifest, a WAL segment or a record payload), `holds_data` (an older or newer segment holds data even header-only) |
| 2, 3 | review, `ultra`, 4 (minor) | ADR-0002, ADR-0012, ADR-0025, ADR-0029, ADR-0033, ADR-0035 still say older databases are refused with `Unsupported` | Fixed in `678b77f`: a dated `### 2026-11-26, Phase 29a` entry, an `Amended:` line and an index note in each |
| 3 | review, `ultra`, 5 (minor) | The row "the only (preallocated, frameless) segment" is tested with a bare 28-byte header, not a zero tail, and never through `plan` | Fixed in `22c7fe2`: the only segment with a zero tail to the segment size, formats 2–5, 7, 255 and byte 1, at `plan` and `open` (log layer) and through the engine; the engine helper's "(preallocated)" corrected (`SimVfs` does not prefer preallocation) |
| 3 | review, `ultra`, 6 (minor) | No test covers "a covered segment of another format is skipped unread" at `plan` level (removing the skip passes the format tests) | Fixed in `22c7fe2`: `a_covered_segment_of_another_format_is_not_read` (log, `plan` and `open`) and `…_through_the_engine` (every storage); both fail with the skip removed or made strict (implementation note) |
| 3 | review, `ultra`, 7 (nit) | The `create` column of the "under a current manifest" rows cannot fail (the manifest check answers first) | Recorded: only the manifest-less rows exercise `segment_holds_data`, and they are complete and mutation-sensitive |
| 2, 3 | review, `ultra`, 8 (nit) | Leftover names and comments (test names with `format_2`, `v7`; a section header; "from segment format 3 on"; `SegmentHeader.format` always 6) | Fixed in `22c7fe2`: six tests renamed (none is listed in `.config/nextest.toml` or `scripts/count-lines.sh`), two section headers and three comments corrected, `plausible_frame`'s first doc line split; the field stays (a header's parsed value) |
| 3 | review, `ultra`, 9 (nit) | A header-only current segment whose format byte rotted to 1 holds data only if a byte after 16 is non-zero (needs a zero salt and a zero CRC, about 2^-96) | Recorded; no change |

Code review of items 4–6 (fresh agent, 2026-11-26; `/code-review` at `high` plus the
reviewer's own old-against-new comparison and tests in a worktree at `503c3b3`): **no
blocking or major finding; no read-path result changes, no resource bound weakened, no test
of current behaviour deleted or weakened.** 4 minor, 5 nits.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| 5 | review, `high`, 1 (minor) | `DeltaRoot::heap_bytes`'s per-chunk term still counts two bit arrays (over-count of 8 bytes per 64 entry slots; conservative) | **Fixed, reversing the coordinator's earlier "kept":** the figure becomes exact before the crash-loop seeds are re-pinned, so they are pinned once; a unit test pins the formula (the re-pin agent's commits) |
| 5 | review, `high`, 2 (minor) | An effect of `9867e73` nobody named: an empty generation reports 0 bytes, not 8, so the budget-freeze gate `active_bytes > 0` is false for an empty active memtable | Recorded: harmless (8 bytes could never be the largest memtable above half the write buffer); no under-count, no lost stall |
| 6 | review, `high`, 3 (minor) | `Table.storage` hands engine code the whole `LsmAuthority`: hooks and inspection without the probe marker, and the unwrapped production traits | ADR-0024's amendment says so; closed by visibility in Phase 29b item 8 (contract change in the 29b spec) |
| 4 | review, `high`, 4 (minor) | ADR-0011's audit amendment still lists `Vfs::local_dir` | Fixed: a dated entry in ADR-0011 |
| 6 | review, `high`, 5 (nit) | `freeze_at` lost the sentence that explains the drained freeze point | Fixed in `b5ad759` (the old sentence on `LsmAuthority::freeze_at`) |
| 5 | review, `high`, 6–7 (nit) | An over-long doc line; `RowSet::insert`'s return value is orphaned | To fix (the re-pin agent, in the column files) |
| 5 | review, `high`, 8 (nit) | `Txn::try_index_scan` has no production caller | Fixed in `e509c7e`: deleted; its test `index::tests::panic_injection_disconnects_and_rebuilds_the_index` calls the crate-private `index_scan_unguarded(.., false)`, the body the method had (without the read guard), so it still asserts `NotCovered` without a wait |
| 4 | review, `high`, 9 (nit) | `let BackupOptions {} = options` is noise | Fixed in `7459ebe`: `backup` takes `_options` (signature unchanged) |

- **2026-11-26, three slow-tier tests failed after item 5.** `async_crash_loops_recover_a_prefix_on_lsm_storage`,
  `…_with_preallocated_segments` and `crash_loop_recovers_every_time_with_lsm` (not in the
  `ci` profile) pass at `1cbb8ea` and fail from `9867e73` on (the coordinator's bisect in a
  separate worktree). Every recovery in them succeeds; what fails is the assertion that a
  pinned seed reaches a given crash path. Cause to be proven, then the seeds re-pinned (a
  separate note follows). Found only because a review run happened to execute the slow tier:
  the per-push profile cannot see it (suggestion box).
- **2026-11-26, a second load-sensitive test.** `facets filtered_counts_over_an_index_built_online::lsm`
  failed once in a `ci` run under host load (3.7 s) and passed 9 of 9 alone. It joins row 88's
  test in Phase 30a.

- **2026-11-26, coordinator: the re-pin and a third load-sensitive test.**
  - The re-pinned `PIN_LSM` is 238 (the smallest seed at or above the old 195 that satisfies
    the test), not 192 (the first from 0, the file's older convention): a pin that moves
    forward shows in the history that it was moved. Kept; the constant's comment says so.
  - `a_failing_help_flush_is_retried_only_after_its_backoff` (`rizzdb-txn`, `tests/lsm_storage.rs`)
    failed in a fast-profile run of the item-10 work under a host load of 13 and passed 5 of 7
    alone there. Run alone 40 times at the pre-P3 commit `9b9f1c0` and 40 times at `3b436f8`
    with a load of 1.5–1.8: 40 of 40 at both. A load-sensitive test, not a regression; it
    joins row 88's and row 94's tests in Phase 30a (row 96).
  - The slow tier (the 56 tests the `ci` profile leaves out) passed 56 of 56 on the re-pinned
    tree, so no other slow test moved between `1cbb8ea` and `main`.

Code review of items 7–10 (fresh agent, 2026-11-26; `/code-review` at `high` plus the
reviewer's own comparison and builds in a worktree at `fac1fac`): no blocking finding; the
feature-off defaults equal the old defaults, no lock, ordering or `debug_assert` was removed,
no test was removed; 2 major, 5 minor, 3 nits.

| Item | Source | Finding | Resolution with commit |
| --- | --- | --- | --- |
| 9 | review, `high`, 1 (major) | `gce-startup.sh` `suite_q3-profile` runs the verify-only `scan-costs` from the plain binary (it exits 2 there since `dd21a4d`) | Fixed in `35732fb`: `$VBIN`, the suite comment corrected; every invocation checked against the spec's table (note below); `check-scripts.sh` ok |
| 8 | review, `high`, 2 (major) | `cargo tree -e features,no-dev --workspace` resolves the host target only: a `testing`/`verify` feature enabled in a `[target.'cfg(…)'.dependencies]` table passes | Fixed in `e38f93c`: `--target all`. Proved on a scratch copy of the workspace (`git archive`) whose `rizzdb-bench` manifest gained `[target.'cfg(target_os = "macos")'.dependencies] rizzdb-txn = { workspace = true, features = ["testing"] }`: the script of `HEAD` passed, the new one failed naming `rizzdb-txn feature "testing"` and the three features it enables. The rule's fixture covers the grep, not the cargo invocation, so no fixture case |
| 8 | review, `high`, 3 (minor) | The `pub mod testing` / `pub struct TestHooks` rule accepts any attribute line containing `cfg(feature = "testing")` (a `cfg_attr(docsrs, doc(cfg(…)))` passes) and ignores `pub(crate)`; nothing forbids `cfg(any(test, feature = "testing"))` elsewhere | Fixed in `e38f93c`: the gate is a line that is exactly `#[cfg(feature = "testing")]` among the attribute lines above the item; `pub(crate)` items are checked, and a `pub(crate)` one may instead have a line that is exactly `#[cfg(test)]` (**interpretation:** the tree's three `#[cfg(test)] pub(crate) mod testing` unit-test helpers in `rizzdb-core/src/batch.rs`, `rizzdb-txn/src/handover.rs`, `synchronous.rs` are not feature-gated test machinery; gating them by the feature would not be behaviour-neutral). New tree-wide rule with fixture `tests/fixtures/testing/cfgs.rs` (8 lines): no `cfg(…)`, `cfg!(…)`, `cfg_attr(…)` names both `test` and `feature = "testing"`, except `cfg(all(feature = "testing", not(loom)))`. Fixture `gates.rs` 6 → 14 lines; no real site tripped either rule |
| 8 | review, `high`, 4 (minor) | Test-only items still public in a production build: `rizzdb_column::oracle`, `Checkpointer::close_log`, `BatchStream::replay`/`replay_through`, `LsmConfig.memtable_bytes` | Fixed in `fc80211`: `mod delta` and `oracle` behind `rizzdb-column/testing` (`delta.rs` stays in the production class of `count-lines.sh`; loom 2 + 7 + 40, the 43 models, warning-free); `close_log`, `replay`, `replay_through` and the `Replay` cursor gated. `memtable_bytes`: **deviation** — a private field breaks every `LsmConfig { .., ..Default::default() }` literal outside the `lsm` module (E0451, checked with rustc), against the spec's construction rule; the field stays `pub` with the opaque type `MemtableOverride`, whose value only `LsmConfig::tiny()` and the gated `LsmConfig::with_memtable_bytes` set; read through `LsmConfig::memtable_bytes()`. 19 literal and 4 assignment sites in tests and `crash.rs` (verify-only) converted. No plain-bench path set it but through `tiny()` |
| 8 | review, `high`, 5 (minor) | `ApplySink::sequence_allocated` and `TableProbe::latest` are required methods that exist only with the feature | Fixed in `509890c`: default bodies under the same gate, `true` (the empty create is refused) and `Unsupported` (the idiom of `index_added`); overrides kept. Proved by removing both overrides of `AppendOnlyColumnar` in the working tree: `cargo check -p rizzdb-txn --features testing` compiles (restored) |
| 4 | review, `high`, 6 (minor) | `backup`'s `_options` lost the guard that a new field of `BackupOptions` cannot go unread | Fixed in `42e4349`: `let BackupOptions {} = options;` restored with a comment saying it fails to compile once a field is added; reverses `7459ebe` |
| 10 | review, `high`, 7 (nit) | The `Column` doc (`batch.rs`) and the `raw_parts_mut` rule's comment say the decoders call `assert_parts`; they call `debug_assert_parts` (empty in release) | Fixed in `0cf3658` |
| 10 | review, `high` | A CRC-valid `CreateIndex` record with invalid band bounds now fails at decode, so `InvalidRecordPolicy::StopBefore` can no longer stop before it (reachable only through an engine bug or corruption that keeps the CRC) | Recorded in the spec by the coordinator |
| 5 | review, `high` (nit) | `index_scan_unguarded(.., wait)` keeps a `false` branch used only by a test | Accepted, no change |
| 9 | review, `high` (nit) | The header is printed before a verify-only subcommand's one-line message | Accepted, no change |
| 9 | review, `high` (nit) | `gce-startup.sh` builds the `verify` binary for every suite | Accepted, no change |
| 10 | review, `high` (nit) | `ValueChunk::push_value` no longer runs `Column::push`'s debug-only admission assertion in the decoders | Accepted, no change |

- **2026-11-26, review fixes of items 7–10 (notes).**
  - **`gce-startup.sh`, subcommand → binary** (dry runs of every suite, `RIZZDB_SUITE_DRY=1`,
    after `35732fb`), against the spec's table of criterion 5:

    | Subcommand | Binary | Spec column |
    | --- | --- | --- |
    | `commit-disk` (12 runs), `eshop` (18), `eshop-analytics` (8), `latency` (24), `lsm-reads` (11), `facet-sel` (4), `backup` (1), `rizzdb-memory larger-than-memory` (2) | `$BIN` (plain) | without `verify` |
    | `recovery` (7) | `$VBIN` | `recovery`'s ratio (rebuilt arm) |
    | `correctness` (1), `scan-costs` (1) | `$VBIN` | only with `verify` |
    | `perf record`/`perf stat` of `eshop-analytics` (3) | `target/prof` (plain profiling build) | without `verify` |

    The header comment of the script (lines 10–11: the `verify` build "for `correctness` and
    `recovery`'s ratio; every timed step runs the measurement build") was left as it is (the
    brief allowed no other edit); it does not name `scan-costs`. For the coordinator.
  - **Checks** before the push (tree of `fc80211`): fmt; clippy `--all-targets`, `--lib
    --bins` and `--release --all-targets` clean; `check-disallowed.sh` ok; `--profile ci
    --no-fail-fast` 1 279/1 279 (load 7–12); `check-scripts.sh` ok; both documentation builds
    clean; loom 2 + 7 + 40 passed with `-D warnings`; `check-bench-plain.sh` ok (11 commands);
    `cargo nextest list --workspace` 1 335 before and after, identical by name.
    `count-lines.sh`: production 57 242 (+17 against 57 225 at `3b39528`), support 2 821, test
    68 776; `rizzdb-column` production 1 040.

- **2026-11-26, coordinator's answers on the review fixes of items 7–10.**
  - `LsmConfig.memtable_bytes` stays a `pub` field whose type (`MemtableOverride`) has a
    private value: a private field would break every `LsmConfig { .., ..Default::default() }`
    literal outside the module (E0451), the form the spec asks for. **Accepted:** without the
    feature only `LsmConfig::tiny()` can set it.
  - The gate lint accepts `#[cfg(test)]` on a `pub(crate) mod testing`: three unit-test helper
    modules use it, and `rizzdb-core` has no `testing` feature. **Accepted:** the spec's rule is
    about what a production build exports; a `cfg(test)` module is in no build but the crate's
    own unit tests.
  - `gce-startup.sh`'s header comment now names `scan-costs` among the `verify` steps
    (comment only).

## Close (2026-11-26)

- **Full checks at `3a35b20`** (separate worktree, `--no-fail-fast`): fmt, clippy, the
  no-feature clippy, `check-disallowed.sh`, nextest default profile 1 335 of 1 335 in 994 s,
  doctest, release clippy, loom (43), both documentation builds, `check-bench-plain.sh`,
  `RIZZDB_STORAGE=column` 1 335 of 1 335 in 886 s, script lint, crash campaign seeds 3000–3049
  300 of 300 in 483 s: passed. `RIZZDB_LSM_TINY=1`: 1 334 of 1 335 in 1 138 s
  (`eshop_paced_analytics_skips_above_its_capacity`, row 88). An earlier run of the default
  profile at `3b436f8`, under more load, failed the same single test.
- **Review of `scripts/count-lines.sh`** (item 1; fresh agent, 2026-11-26, at `83f3d95` and at
  the baseline `63c28dd`, with an independent count by a Python lexer with real brace
  matching): the production total is right within 5 lines (0.01 %); all 19 test files and 6
  support files exist and are correctly classified; no test-only file is counted as
  production. Findings, none of which changes the criterion's verdict:

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| 1 | review of the script, 1 (major by class, 0.49 %) | `memtable/delta.rs` (279 lines) is gated whole behind `testing` since the review fixes of items 7–10 and counts as production | By decision (the 29b spec says so): the file stays in the production class at baseline and now, so the gate buys no reduction |
| 1 | review of the script, 2 (minor) | Item-level gates are invisible: production includes 2 865 lines of `cfg(feature = "testing")` items (0 at the baseline) and 802 of `cfg(test)` items (the same at the baseline); the no-feature build is about 53 400 lines | Stated in the spec's outcome and the close report; whether the milestone's criterion should count the build without the feature is the user's decision (suggestion box) |
| 1 | review of the script, 3 (minor) | The `…test…` pattern also matches `feature = "testing"` on an inline module (5 lines today) | To fix in Phase 29b, before the splits add test files |
| 1 | review of the script, 4–8 (minor) | Blind spots with no occurrence today (an indented test module, a comment between attribute and `mod`); a stale list entry counts zero silently; no completeness check for the test-file list; partial awk failure handling; it counts the working tree, not the commit | To fix in Phase 29b: fail on a missing listed file and on an unlisted `*tests.rs`/`*_loom.rs`; a self-check of the module count; `git ls-files` |
| 1 | review of the script, 9–12 (nit) | `tests/model` is not counted; latent comment-rule cases; locale; `rizzdb-bench` files behind `verify` count as production | Recorded; `export LC_ALL=C` with the fixes above |
