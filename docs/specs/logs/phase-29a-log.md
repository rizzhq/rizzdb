# Phase 29a log

Spec: [phase-29a-deletion.md](../phase-29a-deletion.md). Every claim here rests on **local
checks only** until GitHub Actions starts jobs again (row 81).

## Implementation notes

- **2026-11-26, inputs.** The spec was written from a read-only inventory of `crates/` taken
  at `a3408af` (definitions, callers and line counts of every item of the plan's Phase 29).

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
