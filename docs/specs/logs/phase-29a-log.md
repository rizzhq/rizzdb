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
