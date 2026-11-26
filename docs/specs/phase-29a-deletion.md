# Phase 29a — Deletion

- **Status:** Draft
- **Log:** `docs/specs/logs/phase-29a-log.md`
- **Plan section:** [P3 plan, Phase 29](../p3-plan.md#phase-29--deletion-and-crate-boundaries)
  (split into 29a deletion and 29b crate boundaries, decision-log row 82)
- **ADRs:** amends 0024 (single-implementor traits), 0038 and 0040 (export vestiges), 0036
  and 0018 (format recognition); no new ADR
- **Gate for every claim:** local checks only, until GitHub Actions starts jobs (row 81).

## Goal and exit criteria

Remove code that guards against formats, users and representations that do not exist, and get
test machinery out of production builds. No feature, no performance work, no change to what a
current database does. 29b then moves what is left.

1. **One format check.** A manifest, WAL segment or record payload of any format other than
   the current one is refused by one check that returns
   `Error::UnsupportedFormat { file, kind, found, expected }`. No constant, branch, reason
   string or test encoder for manifest formats 1–7, WAL formats 1–5 or payload formats 1–5
   remains. **No refusal is weakened:** every directory that `open` or `create` refuses today
   is still refused and nothing in it is deleted.
2. **Vestiges are gone:** `ExportMode`, `Exported`, `Vfs::local_dir`; `Chunk.shadows` and its
   bookkeeping; `AnyManifest`; `SyncWriter::as_any_mut`; the unused `Reader` methods; the
   `Representation` trait. `DurableState` leaves production builds (criterion 4).
3. **Single-implementor traits retired:** `TableStorage` and `LsmProbe`.
4. **No test hook is reachable in a build without the `testing` feature:** `TestHooks`, the
   `testing` modules, `DurableState` and `FullStateTarget`, the engine's hook fields and
   setters, `TableProbe`, the merge-all oracle and the test-only thread-local counters compile
   only with `feature = "testing"`. A check builds the workspace without it.
5. **Benchmarks measure a build without test machinery:** `nexdb-bench` builds its measurement
   subcommands without `testing`; verification harnesses need its `verify` feature.
6. **Validated constructors:** `Bands` and `Column` cannot be built or mutated into an invalid
   state from outside their module.
7. **The production line count goes down,** measured by a committed script against a baseline
   taken at the phase's first commit.

## Scope

In: the above. Out, with where it goes:

- Crate moves, `EngineInner`, file splits, lints replaced by visibility: Phase 29b.
- The overlapping `ApplySink` pairs (`index_backfilled`/`set_index_complete`,
  `index_is_backfilled`/`index_complete`): they are two states set at different points of the
  online build, so merging them is a logic change to the build state machine, not a deletion.
  Moved to P4 / 32 with the durable build state (row 83).
- Format constants of run files and index files (a format 1 column run is `StorageCorrupted`;
  a version 1 index file is rebuilt): not in the plan's list, unchanged.
- `ManifestV2`'s name and the `Option<FileRef>` in its entries: renames and layout types are
  not deletions; unchanged.
- `Engine::create` deleting foreign files: Phase 30a. This phase keeps `holds_data`'s name
  rules (P0 checkpoint names, `.seg` leftovers) exactly because 30a has not run yet.

## Design

### Format check (criterion 1)

```rust
/// A file of a format this binary does not read: older or newer. Nothing was changed.
Error::UnsupportedFormat { file: String, kind: FormatKind, found: u32, expected: u32 }
pub enum FormatKind { Manifest, WalSegment, RecordPayload }
```

`Error::Unsupported { message }` keeps its other meanings (an operation an authority does not
support). Rules, per file kind:

| Kind | Recognized by | `found != expected` | Today |
| --- | --- | --- | --- |
| Manifest | the 7-byte magic prefix; byte 7 is the format (`expected = 8`) | `UnsupportedFormat` on the magic alone, no CRC check (the layout is unknown) | formats 0–7: CRC first, a mismatch was `Invalid` (fallback to an older manifest); now refused, which is stricter. Formats above 8: unchanged |
| WAL segment | `SEGMENT_MAGIC`; byte 7 is the format (`expected = 6`) | a segment that is not a torn empty segment (some non-zero byte after the 28-byte header area): `UnsupportedFormat`; a torn empty one stays torn | formats 1–5 `Unsupported` with a per-format message; a format 6 header whose format byte was corrupted to 1 was `WalCorrupted`, now `UnsupportedFormat` (both refuse) |
| Record payload | the payload's format byte inside a CRC-valid frame of a format 6 segment (`expected = 6`) | `UnsupportedFormat` | an older payload was `WalCorrupted` under a manifest and `Unsupported` without one; a newer one `Unsupported` |

- `ManifestDecode::Unsupported` carries the `Error` (or `found`), not a string;
  `is_old_manifest_reason` and the string match in `bootstrap` go. `bootstrap` maps a manifest
  with `found < expected` to `DatabaseExists` as today and returns the error itself for
  `found > expected` as today.
- `legacy_database` and `legacy_unsupported` go. Their job, refusing a manifest-less directory
  that holds an older database, is already done by `holds_data`: `open` returns
  `ManifestMissing` (or the segment's `UnsupportedFormat` where the WAL reader meets it first)
  and `create` returns `DatabaseExists`. `segment_holds_data` treats **every** segment that is
  not a valid format 6 header followed by nothing, and not a torn empty segment, as holding
  data; it no longer parses older layouts.
- `SegmentHeader` becomes single-format: `record_format`, the format 1 header length and frame
  CRC, `disguised_format_2`, `is_format_1_segment`, the per-format offsets of `plausible_frame`
  and `old_format_unsupported` go. The "newer binary" helpers fold into the one check.
- Codec: `FORMAT_1`, `PAYLOAD_FORMAT_2..5` and `encode_record_as` go (`encode_record` writes
  the current format); `decode_record`'s five refusal branches become the one check.
- Manifest: `MANIFEST_V2_MAGIC..V7_MAGIC`, the seven reason strings, the format 1 `Manifest`
  struct and its `encode`, `CHECKPOINT_MAGIC`, `REP_RETIRED_PROJECTION` go. `AnyManifest` goes:
  `newest_valid_manifest` returns `ManifestV2`, callers use its fields.
  `parse_checkpoint_name` stays (used by `holds_data`); `checkpoint_name` moves to test code.
- Test encoders `write_p0_checkpoint`, `write_manifest_v1`, `write_segment`'s `format`
  argument, `FixtureBuilder::wal_format` go. `rewrite_manifest_format` and a new
  `patch_segment_format` (sets byte 7 and recomputes the header CRC) stay as byte patchers.
- **Tests.** The per-version tests (about 25 across `wal.rs`, `codec.rs`, `manifest/tests.rs`,
  both `recovery_v2.rs`) are replaced by one table test per kind, at the log layer and through
  the engine: for `found` in `{0, 1, …, expected − 1, expected + 1, 255}` a current file is
  patched; `open` returns `UnsupportedFormat` with that `found`; `create` returns
  `DatabaseExists` (or the error, for a newer manifest); the directory listing and every
  file's bytes are equal before and after. Two name-rule tests stay: a P0 checkpoint name and
  a `.seg` leftover make `create` refuse and delete nothing. The torn-header and corruption
  tests of the current format stay unchanged.

### Vestiges (criterion 2)

- **Export.** `Vfs::export(&self, name, dest_vfs…) -> Result<u64>` (bytes copied), no mode;
  `Vfs::local_dir` goes from the trait and every implementor; `BackupOptions.mode` and
  `BackupReport.linked_bytes` go; the bench's `--copy` flag goes from the binary and from
  `gce-startup.sh` in the same commit. ADR 0038 and 0040 get a dated amendment: the vestigial
  API of the cut hard-link export was removed (P5 designs it anew, row 63).
- **`Chunk.shadows`**, `Chunk::shadows_below`, `DeltaWriter.shadow_prefix` and
  `shadows_open`, `DeltaRoot.shadow_prefix` and `DeltaRoot::reclaimable_at` go.
  `self.rows.insert(row)` stays.
- **`Representation`** (no implementor) goes.
- **`Reader`** loses `index_lookup`, `index_range`, `index_scan`, `try_index_scan`,
  `scan_table_columns` and `scan`; where `Txn` has callers of its own for one of them it keeps
  an inherent method. The three test and bench implementors shrink accordingly.
- **`SyncWriter::as_any_mut`** goes. The one production downcast (`prune_position`'s install)
  uses a typed accessor on the trait, `fn index_writer(&mut self) -> Option<&mut IndexWriter>`
  (default `None`); `check_bitmap_index_fresh` is test support and moves behind `testing`.
  The trait itself stays: its test double is the unit-test seam of the synchronous machinery.

### Single-implementor traits (criterion 3)

`TableStorage` and `LsmProbe` have one implementor, `LsmAuthority`, and no test double.
`Table.storage` becomes `Option<Arc<LsmAuthority>>` and `TableProbe::lsm()` returns
`Option<&LsmAuthority>`; the trait methods become inherent `pub(crate)` methods with the same
names and bodies. ADR 0024 gets a dated amendment (its decision 2, "the engine names
`LsmAuthority` only in its module and in `open.rs`", no longer holds for these two uses; the
four production traits are unchanged).

Kept, with the reason recorded in the log: `SyncWriter`, `SyncBuild`, `HasLower`, `Queued`,
`Tokened` (each has a test or loom double that the unit and loom tests are written against),
`Reader` (three test and bench implementors), `Executor` (the public extension point that
Phase 30b builds on).

### The `testing` feature (criterion 4)

- Features: `nexdb-log/testing`; `nexdb-lsm/testing`; `nexdb-txn/testing` (enables the two
  below it); `nexdb-query/testing` (enables `nexdb-txn/testing`). Each crate's own tests get
  the feature through a dev-dependency on itself with the feature, or
  `cfg(any(test, feature = "testing"))` where only unit tests use the item. Integration tests
  and the model's users enable it in their dev-dependencies.
- Gated, with **no signature that differs by feature**: hook *state and setters* are gated;
  hook *call sites* go through `#[inline]` helpers that are empty without the feature; an
  `Option<Hook>` parameter that stays in a signature has its hook type's constructors gated.

| Crate | Behind `testing` |
| --- | --- |
| `nexdb-log` | `mod testing` (both files); `DurableState` (`state.rs`) and `recovery::FullStateTarget`; the constructors of `PhaseProbe` |
| `nexdb-lsm` | `FETCH_SEARCH` / `set_fetch_search`; `ROWS_MATERIALIZED` / `rows_materialized` |
| `nexdb-txn` | `TestHooks` and `EngineConfig.test`; `mod testing` (with `FaultyTable`, `ShadowValidator`, `ReadFaults`, `FacetCapture`); the hook fields of `EngineInner` (`checkpoint_hook`, `build_hook`, `create_index_hook`, `backup_hook`, `capture_probe`) and their setters; `set_install_hook`, `set_flush_hook`, `set_index_prune_hook`; `TableProbe` and the `lsm_*` probe wrappers; `check_bitmap_index_fresh`; `sequence_allocated`; the merge-all oracle (`merge_all.rs`, `MERGE_ALL`, `with_merge_all_scan`); the `INJECT` thread-local and `inject_*` |
| `nexdb-query` | `GROUP_KEY_VALUES`, `KERNEL_ROWS` and their readers (`FETCHED` is the production trace and stays) |

- **Reads of `config.test.*`** go through accessors on the engine that return the production
  default without the feature (`work_batch()` exists already).
- **Tuning knobs are not hooks.** A `TestHooks` field that a measurement subcommand needs in a
  build without `testing` and that injects no fault moves to `EngineConfig` proper with a doc
  comment. Expected: `work_batch`, `load_representations`. Each promotion is listed in the
  log; `break_uniqueness`, `inject_*`, `read_faults`, `facet_capture`, `columnar_tables`,
  `conflict_prune_batch` and `max_index_codes` never qualify.
- **Environment switches.** `NEXDB_STORAGE` and `NEXDB_LSM_TINY` are read only with the
  feature (today: only in debug builds), so they also work in a `release` test build and
  cannot affect a production build.
- **Check.** Per push: `cargo clippy --workspace --lib --bins -- -D warnings` (no dev
  dependencies, so no `testing`), added to `AGENTS.md`, the process document and the `fast`
  job. `check-disallowed.sh` gains a rule with a fixture: under `crates/*/src`, a line
  `pub mod testing` or `pub struct TestHooks` must follow a `cfg` naming
  `feature = "testing"`. `nexdb_txn::BUILT_WITH_TESTING: bool` exposes the fact.

### Benchmarks and harnesses (criterion 5)

`nexdb-bench` gets a feature `verify` (off by default) that enables `nexdb-txn/testing`,
`nexdb-query/testing` and compiles `src/verify/` : the `correctness` and `crash` subcommands,
the shadow oracle, the validation arms of measurement subcommands, and any measurement
subcommand that cannot run without a hook after the promotions above (listed in the log).
Without `verify`, a subcommand that lives there prints that it needs
`--features verify` and exits 2; a measurement's validation arm prints
`validation: skipped (no verify feature)`. Every run prints `testing: on|off` from
`BUILT_WITH_TESTING` in its header. The crate's tests and `crash-campaign.sh` build with
`verify`. `gce-startup.sh` builds twice, into separate target directories: `-p nexdb-bench`
for measurements and `--features verify` for the `correctness` step; the measurement binary
is the one every timed step uses. (Edits to that script are the minimum for this; Phase 30b
reworks it.)

### Validated constructors (criterion 6)

- `Bands::decoded` is replaced by `Bands::from_decoded(bounds) -> Result<Bands>`, which
  applies the same rules as the checked constructor for user input; the codec and the index
  file reader map its error to their corruption errors. A test feeds each decoder an invalid
  bounds list.
- `Column`'s `data` and `validity` become private: `data()`, `validity()`,
  `into_parts()`, and `Column::from_parts(data_type, data, validity) -> Result<Column>`, which
  checks that both have the same length and that `data`'s variant matches `data_type`.
  Decoders and kernels that mutate in place take the parts and rebuild. The length check is
  O(1) and always on.

### Line count (criterion 7)

`scripts/count-lines.sh` prints, per crate and in total, source lines that are not in a test
file (reachable only through a `mod` under `cfg(test)`, `cfg(loom)` tests or
`feature = "testing"`), not in an inline test module, and not blank or comment-only. Its output at
the phase's first commit and at each item's last commit goes into the log. The method's known
blind spots (single `#[cfg(test)]` items inside `impl` blocks) are stated in the script.

## Test plan

| Criterion | Check |
| --- | --- |
| 1 | The table tests above (log layer and engine); the unchanged torn-tail, corruption and crash tests; `grep` finds no `FORMAT_[1-5]`, `MANIFEST_V[1-7]`, `PAYLOAD_FORMAT_[2-5]` under `crates/` |
| 2, 3 | The identifiers are gone (`grep`, recorded); the suite passes unchanged apart from deleted tests, each listed in the log with the reason |
| 4 | The no-feature clippy passes; the lint fixture; `cargo tree -e features -p nexdb-bench` shows no `testing` |
| 5 | `nexdb-experiment eshop --help`-level smoke of one measurement subcommand in the no-`verify` build prints `testing: off`; the bench tests pass with `verify` |
| 6 | The two decoder tests; `Column::from_parts` unit tests |
| 7 | The script's totals: last commit below baseline |
| all | Full checks at each batch's done gate; crash campaign (`scripts/crash-campaign.sh`) after items 2–3 and at the phase close |

A deleted test is acceptable only if it tested deleted code. A test of current behaviour that
used a deleted encoder is rewritten, not deleted.

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Trailer `Work-Item: phase-29a/<#>`. Production
lines are net (negative = removed).

| # | Item | Acceptance criteria | Est. prod / test lines | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `count-lines.sh`; baseline in the log | Criterion 7's script | 60 (shell) / 0 | — | Pending | |
| 2 | `UnsupportedFormat`; manifest formats 1–7, `AnyManifest`, `legacy_database` | Criterion 1 for manifests | −350 / −500 | 1 | Pending | |
| 3 | WAL formats 1–5, payload formats 1–5, test encoders, table tests | Criterion 1 | −400 / −1 200 | 2 | Pending | |
| 4 | Export vestiges; ADR 0038, 0040 amendments | Criterion 2 | −80 / −100 | — | Pending | |
| 5 | `Chunk.shadows`, `Representation`, `Reader` methods, `as_any_mut` | Criterion 2 | −150 / −60 | — | Pending | |
| 6 | `TableStorage`, `LsmProbe` retired; ADR 0024 amendment | Criterion 3 | −120 / 0 | — | Pending | |
| 7 | `testing` feature in `nexdb-log` and `nexdb-lsm` | Criterion 4 for those crates | +30 / 0 | 3 | Pending | |
| 8 | `testing` feature in `nexdb-txn` and `nexdb-query`; promotions; env switches; the check and the lint | Criterion 4 | +120 / +20 | 6, 7 | Pending | |
| 9 | `nexdb-bench` `verify` feature; `gce-startup.sh`; `crash-campaign.sh` | Criterion 5 | +80 / 0 | 8 | Pending | |
| 10 | `Bands::from_decoded`, `Column` private fields | Criterion 6 | +60 / +60 | — | Pending | |

Review batches: items 2–3 at `ultra` (on-disk format trust boundary); 4–6 at `high`; 7–9 at
`high`; 10 with 1 at `high`. Each batch's done gate is one run of the full checks on the
commit that holds the batch and its fixes.

## Cut rules

No item is cut by the coordinator: each is an item of the plan's Phase 29, whose completion is
P3's exit criterion 3, so dropping one is a stop-and-ask. If the phase passes +600 net
production lines added by items 7–9 (gating should add little), or an item's diff shows a
logic change that the spec does not name, the coordinator stops that item and either narrows
its design in this spec (a logged contract change) or asks the user.

## Outcome and retro

Filled in at phase close.
