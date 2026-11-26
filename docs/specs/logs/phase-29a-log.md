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
  nexdb-bench         11794          0       2184
  nexdb-column         1092          0        658
  nexdb-core           3262          0       2781
  nexdb-log            8431       1174      12630
  nexdb-lsm            8204          0       7344
  nexdb-query          2630          0       4733
  nexdb-txn           21960       1674      38100
  total               57373       2848      68430
  ```

  `scripts/check-scripts.sh` fails locally on findings in `gce-startup.sh`,
  `check-disallowed.sh` and `fetch-refs.sh` with ShellCheck 0.11.0 (not this item's files;
  `shellcheck scripts/count-lines.sh` is clean); suggestion box.
- **2026-11-26, item 1 committed** as `63c28dd`.
- **2026-11-26, item 2 (manifest format check).** Commits `c8cecc5` (the error), `5475b61`
  (code, unit tests, ADR 0036 and 0018 amendments), `89b89e2` and `cda40ce` (table tests, log
  layer and engine). `scripts/count-lines.sh` at `cda40ce`: production 57 238 (−135 against
  the baseline), support 2 837 (−11), test 68 444 (+14); `nexdb-log` production 8 431 → 8 274,
  `nexdb-core` 3 262 → 3 284 (the new variant and `FormatKind`).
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
  - Interpretations: `checkpoint_name` moved to `nexdb_log::testing` (test support, not a
    `cfg(test)` module: the integration tests of both crates use it); `rewrite_manifest_format`
    now only sets byte 7; `patch_payload_format` (a frame patcher, CRC recomputed) was added
    beside the spec's `patch_segment_format` for the payload rows; the entry-level
    `Error::Unsupported` text ("written by a newer binary") moved from `newest_valid_manifest`
    into `decode_outcome` unchanged. `5475b61` has ≈ 1 430 changed lines (1 073 deletions):
    removing `AnyManifest` and the test encoders breaks every test file that used them, so the
    code and their adaptations land together; the table tests are separate commits.
- **2026-11-26, item 3 (WAL segment and payload format check).** Commits `b58991f` (code,
  unit tests, ADR 0018's second amendment), `6c7b4d3` and `39e297d` (table tests).
  `count-lines.sh` at `39e297d`: production 57 058 (−180 against item 2, −315 against the
  baseline), support 2 816 (−21; −32), test 68 380 (−64; −50); `nexdb-log` production 8 094.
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
  `cargo nextest run --workspace -E 'package(nexdb-log) | binary(recovery_v2) | binary(crash_loop)'`
  (full profile): 317/317 passed; loom (`nexdb-txn`, `nexdb-column`, `nexdb-lsm`, release):
  2 + 7 + 40 passed, no warning; `cargo clippy --workspace --all-targets --release -- -D
  warnings`: clean. `scripts/crash-campaign.sh 2900`, `summary.txt`:

  ```text
  crash campaign: seeds 2900-2949 x storage {reference lsm column} x async {0 50} %, --rows 300 --iterations 2, backups on, per-run limit 600 s
  binary: nexdb-experiment, profile release-checked, commit 39e297d7dbf934eb668c3c0803c16c1b6d4e74b2
  status: complete
  runs: 300, passed: 300, failed: 0, elapsed: 604 s
  ```

  The full tier (tiny-LSM, column-primary, doctests, docs) was not run for items 2–3; it is
  the batch's done gate after the review.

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
| spec | round 1, 11 (major) | Promoting `load_representations` (destructive) and `work_batch` (ADR 0019's bound) to public configuration | Fixed: no promotion |
| spec | round 1, 12 (major) | `Column`: about 90 sites, hot-loop appends, `new`/`typed` unchecked, estimate off | Fixed: `append_with`, checked constructors, a before/after figure with a 3 % stop, +150 / +80 |
| spec | round 1, 13 (major) | `Bands::from_decoded` cannot apply the typed rules | Fixed: type-free rules named; the typed check stays in `IndexDef::validate` |
| spec | round 1, 14–15 (major, minor) | The documentation build without features breaks on links to gated items; `cargo tree` includes dev edges | Fixed: documentation in both configurations; `-e features,no-dev` as a lint rule |
| spec | round 1, 16–17 (major, minor) | How the bench tests get `verify`; `cfg(any(test, …))` hides items from integration tests | Fixed: self dev-dependencies with the feature; `cfg(feature = "testing")` only |
| spec | round 1, 18 (minor) | Environment switches: where read, release test builds | Fixed: stated |
| spec | round 1, 19 (minor) | Duplicate trait methods cannot keep "the same names and bodies" | Fixed: duplicates collapse to one inherent method |
| spec | round 1, 20 (minor) | A typed `index_writer` accessor on `SyncWriter` would point against `nexdb-index`'s dependency direction | Fixed: `as_any_mut` is 29b's (still Phase 29) |
| spec | round 1, 21 (minor) | `Reader::scan` is used by a test as its oracle; `shadow_prefix` changes a heap-bytes figure | Fixed: `scan` stays; the accounting change is named |
| spec | round 1, 22 (minor) | Rows 82–83 not yet in the log; no `refs/` statement; ADR amendments | Rows are committed; "References: none" stated; ADR 0036 and 0018 amended in item 2 |

Spec review, round 2 (a second fresh agent, 2026-11-26): "approvable with listed fixes"; 1
blocking rule fix, 6 major, 8 minor. All fixed in the spec; no third round (the process
allows two), and no finding left a design question open.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 2, 1 (blocking) | A header-only P0 segment (byte 7 = 1) under a current manifest is refused today (`replay_bytes`, `WalReader::read_next`) and was a torn tail under the round-2 draft | Fixed: a P0 class, `UnsupportedFormat { found: 1 }`, never torn; a table row |
| spec | round 2, 2 (major) | The tests table promised `UnsupportedFormat` for WAL `found` 0 and 1, which the classification makes invalid | Fixed: header rows use 2–5, 7, 255; separate rows for 1 and 0 |
| spec | round 2, 3 (major) | `replay_bytes` does not check newer headers today; `newer_segment_format` needs a valid CRC | Fixed: the classifier runs on every segment to be read; the newer row requires a valid CRC; `current_seen` goes |
| spec | round 2, 4 (major) | `recovery`'s verdict is a ratio whose rebuilt arm needs a hook; both functions live in `crash.rs` | Fixed: the functions get their own module; the plain build prints the loaded arm, the `verify` build the ratio |
| spec | round 2, 5 (major) | `latency`, `commit-disk`, `v2`, `v3`, `nexdb-memory` attach `ShadowValidator` inside the commit section; `drop-column`'s check uses `testing` | Fixed: listed; the plain build runs without the validator and says so; the close measurement runs `latency` and `commit-disk` in both builds (to Phase 30b's spec); `drop-column` needs `verify` |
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
