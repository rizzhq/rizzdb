# Phase 29a — Deletion

- **Status:** Draft (round 2)
- **Log:** `docs/specs/logs/phase-29a-log.md`
- **Plan section:** [P3 plan, Phase 29](../p3-plan.md#phase-29--deletion-and-crate-boundaries)
  (split into 29a deletion and 29b crate boundaries, decision-log row 82)
- **ADRs:** amends 0036 and 0018 (format recognition; an older magic is never a fallback),
  0024 (single-implementor traits), 0038 and 0040 (export vestiges); no new ADR
- **References:** none studied; the phase deletes and gates existing code and designs nothing.
- **Gate for every claim:** local checks only, until GitHub Actions starts jobs (row 81).

## Goal and exit criteria

Remove code that guards against formats, users and representations that do not exist, and get
test machinery out of production builds. No feature, no performance work, no change to what a
current database does. 29b then moves what is left.

1. **One format check.** A manifest, WAL segment or record payload of any format other than
   the current one is refused by one check per kind that returns
   `Error::UnsupportedFormat { file, kind, found, expected }`. No constant, branch, reason
   string or test encoder for manifest formats 1–7, WAL formats 1–5 or payload formats 1–5
   remains. **No refusal is weakened:** every directory that `open` or `create` refuses today
   is still refused, and `create` deletes nothing it does not delete today.
2. **Vestiges are gone:** `ExportMode`, `Exported`, `Vfs::local_dir`; `Chunk.shadows` and its
   bookkeeping; `AnyManifest`; five unused `Reader` methods; the `Representation` trait.
   `DurableState` leaves production builds (criterion 4). The "overlapping" `ApplySink` pairs
   are documented as the two states they are (row 85). `SyncWriter::as_any_mut` is 29b's.
3. **Single-implementor traits retired:** `TableStorage` and `LsmProbe`.
4. **No test hook is reachable in a build without the `testing` feature.** A check builds the
   workspace, and its documentation, without it.
5. **Benchmarks measure a build without test machinery:** every measurement subcommand that
   P2's criteria or the comparison table use builds and runs without `testing`.
6. **Validated constructors:** `Bands` and `Column` cannot be built or mutated into an invalid
   state from outside their module.
7. **The production line count goes down, like for like:** measured by a committed script
   whose classification of files is fixed at the phase's first commit.

## Scope

In: the above. Out, with where it goes:

- Crate moves, `EngineInner`, file splits, lints replaced by visibility,
  `SyncWriter::as_any_mut` (its replacement must fit `nexdb-index`'s dependency direction):
  Phase 29b.
- Format constants of run files and index files; `ManifestV2`'s name; the `Option<FileRef>`
  in manifest entries; `REP_RETIRED_PROJECTION` (three lines that keep a `rep = 1` entry
  `Corrupted`, not "newer binary"): unchanged.
- `Engine::create` deleting foreign files: Phase 30a. This phase keeps `holds_data`'s name
  rules (P0 checkpoint names, `.seg` leftovers) because 30a has not run yet.
- Promoting any `TestHooks` field to public configuration: not done (see the feature design).

## Design

### Format check (criterion 1)

```rust
/// A file of a format this binary does not read, older or newer. The file itself was not
/// modified. (For `RecordPayload`, recovery may already have extended the manifest's lease.)
Error::UnsupportedFormat { file: String, kind: FormatKind, found: u32, expected: u32 }
pub enum FormatKind { Manifest, WalSegment, RecordPayload }
```

`Error::Unsupported { message }` keeps its other meanings: an operation an authority does not
support, and a current-format manifest whose *entries* a newer binary wrote (`decode_v8`'s
unknown kinds, edit ops and versions), which `bootstrap` returns as today.

**Manifest** (`expected = 8`). The 7-byte magic prefix matches and byte 7 is not 8:
`UnsupportedFormat` on the magic alone, with no CRC check, for older and newer alike.
`ManifestDecode::Unsupported` carries the `Error`. This is stricter than today for formats 0–7
with a bad CRC (today `Invalid`, a silent fallback to an older manifest, or a leftover that
`create` deletes): an older magic is never a fallback and never a leftover. A torn
current-format write cannot produce it (a tear leaves absent bytes zero, so the prefix does
not match). `bootstrap` maps `found < 8` to `DatabaseExists` and returns the error for
`found > 8`, as today; `is_old_manifest_reason` and the string match go.

**WAL segment** (`expected = 6`). One function classifies a segment's first bytes:

| Header bytes | Class | `read_wal`, `replay_bytes` | `segment_holds_data` |
| --- | --- | --- | --- |
| Magic, byte 7 = 6, 28-byte header CRC valid | current | read frames | as today: a plausible CRC-valid frame follows |
| Magic, byte 7 in 2–5, 28-byte header CRC valid | older | `UnsupportedFormat`, **before any write and whatever follows** (a header-only or preallocated segment too) | **true**, whatever follows |
| Magic, byte 7 above 6 | newer | `UnsupportedFormat`, as `newer_segment_format` decides today | **true**, as today |
| Anything else (no magic, a bad header CRC, byte 7 of 0 or 1) | invalid | torn if every byte after the header area is zero, else `WalCorrupted`, as today | not torn ⇒ true, as today |

- The header area for the torn test stays 16 bytes when byte 7 is 1 and 28 otherwise, so a
  genuine P0 segment (16-byte header, no CRC) with any frame byte is never "torn".
- `replay_bytes` keeps its header check for **every** segment it will read, before recovery
  writes anything.
- `plausible_frame` does **not** filter on the payload's format byte: a CRC-valid frame of any
  payload format makes its segment hold data and is seen by `torn_group`.
- What goes: `record_format`, the format 1 header length and unsalted frame CRC in
  `SegmentHeader`, `is_format_1_segment`, `disguised_format_2`, the per-format frame-header
  lengths, `old_format_unsupported`, `format_6_unsupported`, the constants `FORMAT_2..5`,
  `HEADER_LEN_V1` (its one use becomes a literal with a comment), `FRAME_HEADER_V2` and the
  four reason strings. A current header whose format byte rots fails its CRC and takes the
  invalid path, as today.

**Record payload** (`expected = 6`). `decode_record` runs after the frame's CRC; a format byte
other than 6 is `UnsupportedFormat` (today: `WalCorrupted` for older under a manifest,
`Unsupported` for newer). It is met during replay, after `extend_lease_before_replay`, so the
manifest may have been rewritten; the segment is untouched. `FORMAT_1`, `PAYLOAD_FORMAT_2..5`
and `encode_record_as` go.

**Manifest-less directories.** `legacy_database` and `legacy_unsupported` go; they only chose
the error text. `plan` returns `ManifestMissing` before any WAL read when no valid manifest
exists and `holds_data` is true; `bootstrap` returns `DatabaseExists` through `holds_data`,
which is at least as inclusive as today by the table above.

**Other deletions:** `MANIFEST_V2_MAGIC..V7_MAGIC`, the seven reason strings, the format 1
`Manifest` struct and its `encode`, `CHECKPOINT_MAGIC`. `AnyManifest` goes:
`ManifestV2::decode` and `ManifestV2::decode_outcome` replace its functions,
`newest_valid_manifest` returns `ManifestV2`. `parse_checkpoint_name` stays (`holds_data`);
`checkpoint_name` moves to test code. Test encoders `write_p0_checkpoint`,
`write_manifest_v1`, `write_segment`'s `format` argument and `FixtureBuilder::wal_format` go;
`rewrite_manifest_format` and a new `patch_segment_format` (sets byte 7, recomputes the header
CRC) stay as byte patchers.

**Tests.** The per-version tests (about 25 across `wal.rs`, `codec.rs`, `manifest/tests.rs`,
both `recovery_v2.rs`) are replaced by table tests, at the log layer and through the engine.
"Unchanged" means the directory listing and every file's bytes are equal before and after.

| Case (`found` in `{0 … expected−1, expected+1, 255}` where a version applies) | `open` | `create` | Unchanged |
| --- | --- | --- | --- |
| Newest manifest patched, alone and above an older valid manifest | `UnsupportedFormat` | `DatabaseExists` (`found < 8`), the error (`found > 8`) | yes |
| Under a current manifest: the only (preallocated, frameless) segment's header patched | `UnsupportedFormat` | `DatabaseExists` | yes |
| Under a current manifest: a later segment's header patched | `UnsupportedFormat` | `DatabaseExists` | yes |
| Under a current manifest: one frame's payload format patched (frame CRC recomputed) | `UnsupportedFormat` | `DatabaseExists` | segments yes; the manifest may differ |
| No manifest: a patched segment with data; a header-only older segment; a header-only newer segment; a current segment whose frames are all of a patched payload format | `ManifestMissing` | `DatabaseExists` | yes |
| No manifest: a P0 checkpoint name above timestamp 0; a `.seg` leftover; a P0 segment (16-byte header) with a frame byte | `ManifestMissing` | `DatabaseExists` | yes |
| No manifest: a current header followed by zeros only | as today | deletes it, as today | — |

The torn-header, corruption and crash tests of the current format stay unchanged.

### Vestiges (criterion 2)

- **Export.** `Vfs::export` returns `Result<u64>` (bytes copied) and takes no mode;
  `Vfs::local_dir` goes from the trait and every implementor; `BackupOptions.mode` and
  `BackupReport.linked_bytes` go; the bench's `--copy` flag goes from the binary and from
  `gce-startup.sh` in the same commit. ADR 0038 and 0040 get a dated amendment.
- **`Chunk.shadows`**, `Chunk::shadows_below`, `DeltaWriter.shadow_prefix` and
  `shadows_open`, `DeltaRoot.shadow_prefix` and `DeltaRoot::reclaimable_at` go;
  `self.rows.insert(row)` stays. `DeltaRoot`'s heap-bytes figure drops by the prefix it no
  longer holds (an accounting change; tests that pin the figure are updated and listed).
- **`Representation`** (no implementor) goes.
- **`Reader`** loses `index_lookup`, `index_range`, `index_scan`, `try_index_scan` and
  `scan_table_columns`. `scan` stays: `tests/query.rs` uses it through the trait as its
  oracle. `Txn` keeps an inherent method where it has callers of its own; the test and bench
  implementors shrink.
- **`ApplySink`.** `index_backfilled`/`index_is_backfilled` (the tree's `Backfilled` state)
  and `set_index_complete`/`index_complete` (the commit section's `complete` set) are two
  states set at different points of the online build, not one idea twice. Nothing is merged;
  the trait's doc comments say which state each pair is and why both exist, and the triage row
  is closed as "not a duplicate" (row 85).

### Single-implementor traits (criterion 3)

`TableStorage` and `LsmProbe` have one implementor, `LsmAuthority`, and no test double.
`Table.storage` becomes `Option<Arc<LsmAuthority>>` (`Table::with_faults` replaces only the
four production traits, so the read-fault wrapper is unaffected) and `TableProbe::lsm()`
returns `Option<&LsmAuthority>`. Trait methods become inherent `pub(crate)` methods with the
same bodies; where both traits declare the same method (`trees`, `flush_oldest`) or the trait
impl only delegates to an existing inherent method (`set_install_hook`, `set_flush_hook`), one
inherent method remains. ADR 0024 gets a dated amendment.

Kept, with the reason in the log: `SyncWriter`, `SyncBuild`, `HasLower`, `Queued`, `Tokened`
(each has a test or loom double the unit and loom tests are written against), `Reader`,
`Executor` (the extension point Phase 30b builds on).

### The `testing` feature (criterion 4)

- **Features:** `nexdb-log/testing`; `nexdb-lsm/testing`; `nexdb-txn/testing` (enables both);
  `nexdb-query/testing` (enables `nexdb-txn/testing`). Items are gated with
  `#[cfg(feature = "testing")]` only, never `cfg(any(test, …))`; each crate gets the feature
  for all its own tests through a dev-dependency on itself with the feature, and other crates'
  tests through their dev-dependencies.
- **Rule:** no public *function* signature differs by feature; struct fields may. A struct
  with a gated field is built outside its crate with `..Default::default()` (the no-feature
  build enforces it for `nexdb-bench`).

**What is a hook, and what is not:**

| Stays in production builds | Behind `testing` |
| --- | --- |
| `SimVfs` and `CheckedVfs` (an in-memory VFS and the commit-section I/O check; measurements and the doctest use `SimVfs`) | `nexdb-log`: `mod testing` (both files), `DurableState` (`state.rs`), `recovery::FullStateTarget`, `PhaseProbe`'s constructors |
| `TableProbe`'s read-only statistics and the `lsm_*` wrappers that read them (`status`, `row_runs`, `run_ids`, `group_histogram`, key and version counts) and the manual maintenance actions (`lsm_flush_oldest`, `lsm_compact`, `lsm_compact_level0`): until Phase 30b the embedder drives maintenance with them | `nexdb-txn`: `TestHooks` and `EngineConfig.test`; `mod testing`; `AppendOnlyColumnar` (`columnar.rs`, reachable only through `TestHooks::columnar_tables`) and its branches in `open.rs` and `ddl.rs`; `RefAuthority::with_apply_checks`; every hook field of `EngineInner` and every `set_*_hook`; `TableProbe`'s oracle-only methods (`latest`, `sink_calls`); `check_bitmap_index_fresh`; `sequence_allocated`; the merge-all oracle (`merge_all.rs`, `MERGE_ALL`, `with_merge_all_scan`); `INJECT` and `inject_*` |
| `Txn`'s debug-build cross-check on `TableProbe` (`changed_after`, `key_changed_after`) | `nexdb-lsm`: `FETCH_SEARCH`/`set_fetch_search`, `ROWS_MATERIALIZED`/`rows_materialized` |
| `capture_scan_stats` and `FETCHED` (the production trace) | `nexdb-query`: `GROUP_KEY_VALUES`, `KERNEL_ROWS` and their readers |

- If the implementer finds a `TableProbe` or `lsm_*` method that fits neither column's
  description, it is listed in the log and classified by the coordinator before it is gated.
- **Reads of `config.test.*`** go through accessors on `EngineConfig` (it is read in
  `open.rs` before an engine exists) that return the production default without the feature.
- **No promotion.** No `TestHooks` field becomes public configuration: `work_batch` is ADR
  0019's work bound and `load_representations` is destructive. A measurement that set one
  uses the default without the feature (next section).
- **Environment switches.** `NEXDB_STORAGE` and `NEXDB_LSM_TINY` are read only with the
  feature, in `nexdb-txn` as today (`nexdb-lsm` only documents the effect). Today they are
  read in debug builds only; after this, release *test* builds honour them too and a
  production build of either profile never does.
- **Checks.** Per push: `cargo clippy --workspace --lib --bins -- -D warnings`, which builds
  no dev-dependency and so no `testing` (resolver 3; no member enables it through a normal
  dependency). `check-disallowed.sh` gains two rules: `cargo tree -e features,no-dev
  --workspace` names no `testing` or `verify` feature; and, with a fixture, a
  `pub mod testing` or `pub struct TestHooks` line under `crates/*/src` follows a
  `cfg(feature = "testing")`. Full tier: the documentation builds warning-free both without
  features (today's command) and with `--all-features`; intra-doc links from production docs
  to gated items are reworded. `nexdb_txn::BUILT_WITH_TESTING: bool` exposes the fact.
  `AGENTS.md`, the process document and `ci.yml` change with the commands.

### Benchmarks and harnesses (criterion 5)

`nexdb-bench` gets a feature `verify` (off by default; enables `nexdb-txn/testing` and
`nexdb-query/testing`) and a dev-dependency on itself with it, so its tests always have it.

| Without `verify` (measurement build) | Only with `verify` |
| --- | --- |
| `eshop`, `eshop-analytics`, `latency`, `commit-disk`, `lsm-reads`, `backup`, `facet-sel`, `facet-plan`, `column-scan`, `drop-column`, `new-values`, `help-tail`, `manifest-install`, `v2`, `v3`; `recovery`'s loaded arm; `nexdb-memory` | `correctness`, `crash`; `scan-costs` (reports the gated kernel counters); `recovery`'s rebuilt arm (`load_representations`); every validation arm that uses the shadow oracle or a hook; `nexdb-memory`'s self-tests that need a hook |

- A subcommand or arm that needs `verify` and is run without it prints one line saying so; a
  whole subcommand exits 2, an arm prints `skipped (no verify feature)` and the run goes on.
- A left-column subcommand that sets `test.work_batch` today runs with the default. If the
  implementer finds that this changes what it measures, or that a left-column subcommand
  cannot run without a hook, the item stops and the coordinator decides by a contract change.
  **A subcommand that P2's criteria or the comparison table use never moves right without a
  stop-and-ask.**
- Every run prints `testing: on|off` (from `BUILT_WITH_TESTING`, the engine's feature, which a
  workspace test build turns on regardless of `verify`) in its header; code under
  `cfg(not(feature = "verify"))` assumes nothing about `testing`.
- `crash-campaign.sh` builds with `--features verify`. `gce-startup.sh` builds twice into
  separate target directories, `-p nexdb-bench` for every timed step and `--features verify`
  for the `correctness` step; no other edit (Phase 30b reworks the script).

### Validated constructors (criterion 6)

- **`Bands`.** `Bands::decoded` is replaced by `Bands::from_decoded(bounds) -> Result<Bands>`
  with the type-free rules: 1 to 255 bounds, strictly ascending, one value variant. The typed
  check (`Bands::check(ty)` through `IndexDef::validate`) stays where the column type is
  known. The WAL codec and the index-file reader map the error to their corruption errors, so
  an invalid record now fails at decode, not at catalog validation. The codec's round-trip
  proptest generates valid bounds; a test feeds each decoder an invalid list.
- **`Column`.** `data` and `validity` become private. Reads: `data()`, `validity()`,
  `into_parts()`. Construction: `Column::new` and `Column::typed` check, always, that both
  parts have the same length and that the variant matches the type. In-place appends go
  through one method in `batch.rs`,
  `fn append_with<R>(&mut self, f: impl FnOnce(&mut ColumnVec, &mut Vec<bool>) -> R) -> R`,
  which checks the two lengths once after `f` (O(1)); decoders call it once per chunk, not per
  value. Before and after the item, the log records the local time of
  `eshop-analytics`' Q2 and Q3 at 1 M lines (median of 5): a difference above 3 % stops the
  item.

### Line count (criterion 7)

`scripts/count-lines.sh` prints, per crate and in total, lines that are not blank or
comment-only, in three classes fixed by rules and a path list in the script: **test** (files
reachable only through a `mod` under `cfg(test)` or `cfg(loom)`, inline test modules,
`tests/` directories), **support** (the files this phase gates behind `testing`, listed by
path at item 1: `nexdb-log/src/testing.rs`, `testing/full_state.rs`, `state.rs`,
`nexdb-txn/src/testing.rs`, `columnar.rs`, `lsm/colscan/merge_all.rs`) and **production**
(the rest). The baseline at item 1 uses the same list, so gating a file moves nothing between
classes. The criterion is on the production class; the log reports all three after each item.

## Test plan

| Criterion | Check |
| --- | --- |
| 1 | The table tests; the unchanged torn-tail, corruption and crash tests; the crash campaign after items 2–3; no `FORMAT_[1-5]`, `MANIFEST_V[1-7]`, `PAYLOAD_FORMAT_[2-5]` under `crates/` |
| 2, 3 | The identifiers are gone (`grep`, recorded); every deleted test is listed in the log with the deleted code it tested |
| 4 | The no-feature clippy and both documentation builds pass; the two lint rules |
| 5 | `nexdb-experiment eshop` at smoke scale in the plain release build prints `testing: off`; the bench tests pass |
| 6 | The decoder tests; `Column` unit tests for each constructor and `append_with`; the Q2/Q3 figures |
| 7 | The script: production total below the baseline |
| all | Full checks at each batch's done gate and at the close |

A deleted test is acceptable only if it tested deleted code. A test of current behaviour that
used a deleted encoder is rewritten.

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Trailer `Work-Item: phase-29a/<#>`. Production
lines are net (negative = removed).

| # | Item | Acceptance criteria | Est. prod / test lines | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `count-lines.sh`; baseline in the log | Criterion 7's script | 80 (shell) / 0 | — | Pending | |
| 2 | `UnsupportedFormat`; manifest formats 1–7, `AnyManifest`, `legacy_database`; ADR 0036, 0018 amendments | Criterion 1 for manifests | −350 / −500 | 1 | Pending | |
| 3 | WAL formats 1–5, payload formats 1–5, test encoders, table tests | Criterion 1 | −400 / −1 200 | 2 | Pending | |
| 4 | Export vestiges; ADR 0038, 0040 amendments | Criterion 2 | −80 / −100 | — | Pending | |
| 5 | `Chunk.shadows`, `Representation`, `Reader` methods, `ApplySink` docs | Criterion 2 | −140 / −60 | — | Pending | |
| 6 | `TableStorage`, `LsmProbe` retired; ADR 0024 amendment | Criterion 3 | −120 / 0 | — | Pending | |
| 7 | `testing` feature in `nexdb-log` and `nexdb-lsm` | Criterion 4 for those crates | +40 / 0 | 3 | Pending | |
| 8 | `testing` feature in `nexdb-txn` and `nexdb-query`; env switches; the checks and lints | Criterion 4 | +250 / +30 | 6, 7 | Pending | |
| 9 | `nexdb-bench` `verify` feature; `gce-startup.sh`; `crash-campaign.sh` | Criterion 5 | +120 / 0 | 8 | Pending | |
| 10 | `Bands::from_decoded`; `Column` private fields (about 90 access sites) | Criterion 6 | +150 / +80 | — | Pending | |

Review batches: items 2–3 at `ultra` (an on-disk format trust boundary; run as `max`, row
84); 4–6 at `high`; 7–9 at `high`; 10 with 1 at `high`. Each batch's done gate is one run of
the full checks on the commit that holds the batch and its fixes.

## Cut rules

No item is cut by the coordinator: completing Phase 29's items is P3's exit criterion 3, so
dropping one is a stop-and-ask. If items 7–9 together add more than 800 net production lines,
or an item's diff shows a behaviour change this spec does not name, the coordinator stops the
item and either narrows its design here (a logged contract change) or asks the user.

## Outcome and retro

Filled in at phase close.
