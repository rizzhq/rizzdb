# Phase 29a — Deletion

- **Status:** Implemented (2026-11-26; approved by the coordinator under delegation, decision-log row 86; closed by row 97)
- **Log:** `docs/archive/phases/logs/phase-29a-log.md`
- **Plan section:** [P3 plan, Phase 29](../p3-plan.md#phase-29--deletion-and-crate-boundaries)
  (split into 29a deletion and 29b crate boundaries, decision-log row 82)
- **ADRs:** amends ADR-0036 and ADR-0018 (format recognition; an older magic is never a fallback),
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
   are documented as the two states they are (row 85). `SyncWriter::as_any_mut` is 29c's.
3. **Single-implementor traits retired:** `TableStorage` and `LsmProbe`.
4. **No test hook is reachable in a build without the `testing` feature.** A check builds the
   workspace, and its documentation, without it.
5. **Benchmarks measure a build without test machinery:** every measurement subcommand that
   P2's criteria or the comparison table use builds and runs without `testing`.
6. **Validated constructors:** `Bands` and `Column` cannot be built or mutated into an invalid
   state from outside their module, **with one confined exception** (contract change of
   2026-11-26, row 95): the four column decoders of `rizzdb-lsm` append through a raw accessor
   that a lint confines to them, and check the result in debug builds only.
7. **The production line count goes down, like for like:** measured by a committed script
   whose classification of files is fixed at the phase's first commit.

## Scope

In: the above. Out, with where it goes:

- Crate moves, `EngineInner`, file splits, lints replaced by visibility,
  `SyncWriter::as_any_mut` (its replacement must fit `rizzdb-index`'s dependency direction):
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
current-format write cannot produce a non-zero wrong byte. **Byte 7 = 0 keeps today's rule**
(the CRC first: a mismatch is `Invalid`, a torn file that recovery falls back past; only a
CRC-valid file is `UnsupportedFormat { found: 0 }`): the magic's own bytes 5 and 6 are zero,
so a file whose first bytes were written and whose rest reads as zeros matches the prefix
with byte 7 = 0, and refusing it would make a database unopenable after a crash that tore
the manifest inside its first sector (contract change of 2026-11-26, from the `ultra` review;
before it the rule was "on the magic alone" for every value). `bootstrap` maps `found < 8` to `DatabaseExists` and returns the error for
`found > 8`, as today; `is_old_manifest_reason` and the string match go.

**WAL segment** (`expected = 6`). One classifier looks at a segment's first bytes, before the
name and contiguity checks, and every reader uses it:

| Header bytes | Class | `read_wal`, `replay_bytes` | `segment_holds_data` |
| --- | --- | --- | --- |
| Magic, byte 7 = 6, 28-byte header CRC valid | current | read frames | as today: a plausible CRC-valid frame follows |
| Magic, byte 7 in 2–5, 28-byte header CRC valid | older | `UnsupportedFormat`, **whatever follows** (a header-only or preallocated segment too) | **true**, whatever follows |
| Magic, byte 7 above 6, 28-byte header CRC valid (today's `newer_segment_format`) | newer | `UnsupportedFormat` | **true**, as today |
| Magic, byte 7 = 1 (a P0 header has 16 bytes and no CRC) | P0 | `UnsupportedFormat { found: 1 }`, **never torn** (today: refused as a P0 segment even when header-only) | true if any byte after byte 16 is non-zero, as today |
| Anything else (no magic, a bad header CRC, byte 7 = 0) | invalid | torn if every byte after the header area is zero, else `WalCorrupted`, as today. The area is today's `torn_header` rule unchanged: 16 bytes when byte 7 is 1 (reachable here only without the magic), else 28 | not torn ⇒ true, as today |

- `replay_bytes` runs the classifier on **every** segment it will read, before recovery writes
  anything, and returns `UnsupportedFormat` for older, newer and P0 alike (today it checks
  only older formats and stops at the first current segment; `current_seen` goes, and a newer
  header is no longer first met after the lease extension).
- A current header whose format byte rots to 1 was `WalCorrupted` and is now
  `UnsupportedFormat { found: 1 }`; rotted to anything else it fails its CRC and takes the
  invalid path as today. Both refuse.
- `plausible_frame` does **not** filter on the payload's format byte: a CRC-valid frame of any
  payload format makes its segment hold data and is seen by `torn_group`.
- What goes: `record_format`, the format 1 header length and unsalted frame CRC in
  `SegmentHeader`, `is_format_1_segment`, `disguised_format_2`, the per-format frame-header
  lengths, `old_format_unsupported`, `format_6_unsupported`, `format_6_payload_format`,
  `newest_format`, the constants `FORMAT_2..5`, `HEADER_LEN_V1` (its uses become a literal
  with a comment), `FRAME_HEADER_V2` and the four reason strings.

**Record payload** (`expected = 6`). The WAL reader checks the payload's first byte after the
frame's CRC, at both places that decode a frame (`read_next` and `torn_group`), and returns
`UnsupportedFormat` for any value other than 6 (today: `WalCorrupted` for older under a
manifest, `Unsupported` for newer; `newer_payload` goes). `decode_record` no longer sees
another format. The check is met during replay, after `extend_lease_before_replay`, so the
manifest may have been rewritten; the segment is untouched. `FORMAT_1`,
`PAYLOAD_FORMAT_2..5` and `encode_record_as` go.

**Manifest-less directories.** `legacy_database` and `legacy_unsupported` go; they only chose
the error text. `plan` returns `ManifestMissing` without replaying when no valid manifest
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

| Case | `open` | `create` | Unchanged |
| --- | --- | --- | --- |
| Newest manifest's byte 7 patched to each of 1–7, 9, 255 (CRC left invalid), and to 0 with a valid CRC; alone and above an older valid manifest | `UnsupportedFormat` | `DatabaseExists` (`found < 8`), the error (`found > 8`) | yes |
| Above a valid manifest: a newer manifest file that is the magic's first five bytes followed by zeros (at lengths 8, 512 and the full length), and one with byte 7 = 0 and an invalid CRC | opens from the older manifest, as today | `DatabaseExists` | — |
| Under a current manifest: the only (preallocated, frameless) segment's header patched to each of 2–5, 7, 255 (CRC recomputed) | `UnsupportedFormat` | `DatabaseExists` | yes |
| The same for a later segment | `UnsupportedFormat` | `DatabaseExists` | yes |
| Under a current manifest: a segment's byte 7 set to 1, header-only and with frames | `UnsupportedFormat { found: 1 }` | `DatabaseExists` | yes |
| Under a current manifest: the last, frameless segment's byte 7 set to 0 (invalid class, zeros after the header) | succeeds as a torn tail, as today | `DatabaseExists` | — |
| Under a current manifest: one frame's payload format patched to each of 0–5, 7, 255 (frame CRC recomputed) | `UnsupportedFormat` | `DatabaseExists` | segments yes; the manifest may differ |
| No manifest: an older or newer segment with data; a header-only older segment; a header-only newer segment; a current segment whose frames are all of a patched payload format | `ManifestMissing` | `DatabaseExists` | yes |
| No manifest: a P0 checkpoint name above timestamp 0; a `.seg` leftover; a P0 segment with a frame byte | `ManifestMissing` | `DatabaseExists` | yes |
| No manifest: a current header followed by zeros only | as today | deletes it, as today | — |

The torn-header, corruption and crash tests of the current format stay unchanged.

### Vestiges (criterion 2)

- **Export.** `Vfs::export` returns `Result<u64>` (bytes copied) and takes no mode;
  `Vfs::local_dir` goes from the trait and every implementor; `BackupOptions.mode` and
  `BackupReport.linked_bytes` go; the bench's `--copy` flag goes from the binary and from
  `gce-startup.sh` in the same commit. ADR-0038 and ADR-0040 get a dated amendment.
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
inherent method remains. ADR-0024 gets a dated amendment.

Kept, with the reason in the log: `SyncWriter`, `SyncBuild`, `HasLower`, `Queued`, `Tokened`
(each has a test or loom double the unit and loom tests are written against), `Reader`,
`Executor` (the extension point Phase 30b builds on).

### The `testing` feature (criterion 4)

- **Loom.** A crate's dev-dependency on itself makes cargo build its plain library under
  `--cfg loom` too, so `loom` becomes a `[target.'cfg(loom)'.dependencies]` entry of
  `rizzdb-txn` (as `rizzdb-lsm` has it), and the loom command must pass, warning-free, after
  each of items 7 and 8 (contract clarification of 2026-11-26, from the 29b spec's review).
- **Features:** `rizzdb-log/testing`; `rizzdb-lsm/testing`; `rizzdb-txn/testing` (enables both);
  `rizzdb-query/testing` (enables `rizzdb-txn/testing`). Items are gated with
  `#[cfg(feature = "testing")]` only, never `cfg(any(test, …))`; each crate gets the feature
  for all its own tests through a dev-dependency on itself with the feature, and other crates'
  tests through their dev-dependencies.
- **Rule:** no public *function* signature differs by feature; struct fields may. A struct
  with a gated field is built outside its crate with `..Default::default()` (the no-feature
  build enforces it for `rizzdb-bench`).

**What is a hook, and what is not:**

| Stays in production builds | Behind `testing` |
| --- | --- |
| `SimVfs` and `CheckedVfs` (an in-memory VFS and the commit-section I/O check; measurements and the doctest use `SimVfs`) | `rizzdb-log`: `mod testing` (both files), `DurableState` (`state.rs`), `recovery::FullStateTarget`, `PhaseProbe` and the field `DurableConfig.phase_probe` |
| `TableProbe`'s read-only statistics (`key_count`, `version_count`, `changed_after`, `key_changed_after`) and the engine's `lsm_*` methods that read statistics or run maintenance by hand (`lsm_stats`, `lsm_cache_stats`, the status, run and histogram readers, `lsm_flush`, `lsm_freeze`, `lsm_drain_level0`, `lsm_compact_all` and the compaction steps they call): until Phase 30b the embedder drives maintenance with them | `rizzdb-txn`: `TestHooks` and `EngineConfig.test`; `mod testing`; `AppendOnlyColumnar` (`columnar.rs`) and its branches in `open.rs` and `ddl.rs`; `RefAuthority::with_apply_checks`; every hook and probe field and its setter, on `EngineInner` (`checkpoint_hook`, `build_hook`, `create_index_hook`, `backup_hook`, `capture_probe`/`set_capture_probe`), on `LsmAuthority` (`install_hook`, `flush_hook`) and on the index (`prune_hook`); the oracle-only `latest`, `sink_calls` and `SinkCalls`; `check_bitmap_index_fresh`; `create_ordered_index_empty`, its `empty` branch in the create path and `ApplySink::sequence_allocated`; the merge-all oracle (`merge_all.rs`, `MERGE_ALL`, `with_merge_all_scan`); `INJECT` and `inject_*`; the call sites that take `testing` types (`ReadFaults::wrap` in `open.rs`, `FacetCaptureHook` in `facets.rs`) as `cfg` blocks |
| `Txn`'s debug-build cross-check on `TableProbe` | `rizzdb-lsm`: `FETCH_SEARCH`/`set_fetch_search`, `ROWS_MATERIALIZED`/`rows_materialized` |
| `capture_scan_stats` and `FETCHED` (the production trace) | `rizzdb-query`: `GROUP_KEY_VALUES`, `KERNEL_ROWS` and their readers |

- Any other public item or field the implementer finds that exists only for tests, and any
  item that fits neither column's description, is listed in the log and classified by the
  coordinator before it is gated.
- **Reads of `config.test.*`** go through `pub` accessors on `EngineConfig` (it is read in
  `open.rs` before an engine exists, and `rizzdb-memory` reads the work batch) that return the
  production default without the feature.
- **No promotion.** No `TestHooks` field becomes public configuration: `work_batch` is ADR
  0019's work bound and `load_representations` is destructive. A measurement that set one
  uses the default without the feature (next section).
- **Environment switches.** `RIZZDB_STORAGE` and `RIZZDB_LSM_TINY` are read only with the
  feature, in `rizzdb-txn` as today (`rizzdb-lsm` only documents the effect). Today they are
  read in debug builds only; after this, release builds *with the feature* (tests, the
  `verify` bench binary, the crash campaign) honour them too, and a build without it never
  does. The bench header prints the effective storage and LSM settings.
- **Checks.** Per push: `cargo clippy --workspace --lib --bins -- -D warnings`, which builds
  no dev-dependency and so no `testing` (resolver 3; no member enables it through a normal
  dependency). `check-disallowed.sh` gains two rules: `cargo tree -e features,no-dev
  --workspace` names no `testing` or `verify` feature; and, with a fixture, a
  `pub mod testing` or `pub struct TestHooks` line under `crates/*/src` follows a
  `cfg(feature = "testing")`. Full tier: the documentation builds warning-free both without
  features (today's command) and with `--all-features`; intra-doc links from production docs
  to gated items are reworded. `rizzdb_txn::BUILT_WITH_TESTING: bool` exposes the fact.
  `AGENTS.md`, the process document and `ci.yml` change with the commands.

### Benchmarks and harnesses (criterion 5)

`rizzdb-bench` gets a feature `verify` (off by default; enables `rizzdb-txn/testing` and
`rizzdb-query/testing`) and a dev-dependency on itself with it, so its tests always have it.

| Without `verify` (measurement build) | Only with `verify` |
| --- | --- |
| `eshop`, `eshop-analytics`, `lsm-reads`, `backup`, `facet-sel`, `facet-plan`, `column-scan`, `new-values`, `help-tail`, `manifest-install`, `rizzdb-memory larger-than-memory` (clean today); `latency`, `commit-disk`, `v2`, `v3` and `rizzdb-memory`'s default mode **without their shadow validator**; `recovery`'s loaded arm | `correctness`, `crash`; `scan-costs` (reports the gated kernel counters); `drop-column` (its result check reads runs through `testing`); `recovery`'s rebuilt arm and its ratio; the shadow validator of the subcommands on the left; `rizzdb-memory`'s self-tests that need a hook |

- **The shadow validator is not free.** `ShadowValidator::attach` subscribes inside the commit
  section, so `latency` and `commit-disk` in the plain build measure a lighter commit path
  than P2's runs did. The plain build prints `validation: skipped (no verify feature)`; with
  `verify` both subcommands behave as in P2. Phase 30b's close measurement runs these two in
  both builds, so the report shows the deployed figure and the like-for-like bridge to P2.
- **`recovery`.** The two recovery functions leave `crash.rs` (which needs `testing` at module
  level) for their own module. The plain build runs the loaded arm and prints its times with
  no ratio and no verdict line; the ratio against the rebuilt arm
  (`TestHooks::load_representations`) comes from the `verify` build.
- A subcommand that needs `verify` and is run without it prints one line saying so and exits 2.
- If the implementer finds a left-column subcommand that cannot run without a `testing` item
  other than those named here, the item stops and the coordinator decides by a contract
  change; moving a subcommand that P2's criteria or the comparison table use to the right is
  a stop-and-ask.
- Every run prints `testing: on|off` (from `BUILT_WITH_TESTING`, the engine's feature, which a
  workspace test build turns on regardless of `verify`) in its header; code under
  `cfg(not(feature = "verify"))` assumes nothing about `testing`.
- `crash-campaign.sh` builds with `--features verify`. `gce-startup.sh` builds twice into
  separate target directories and gets a second binary variable: the plain binary for every
  timed step, the `verify` binary for `correctness` and for `recovery`'s ratio; the `--copy`
  flag goes. No other edit (Phase 30b reworks the script).
- `scripts/check-bench-plain.sh` builds `-p rizzdb-bench` without features and runs every
  left-column command that `suite_p2` uses at the smallest scale, failing unless each exits 0
  and prints `testing: off`. It joins the full tier.

### Validated constructors (criterion 6)

- **`Bands`.** `Bands::decoded` is replaced by `Bands::from_decoded(bounds) -> Result<Bands>`
  with the type-free rules: 1 to 255 bounds, strictly ascending, one value variant. The typed
  check (`Bands::check(ty)` through `IndexDef::validate`) stays where the column type is
  known. The WAL codec and the index-file reader map the error to their corruption errors, so
  an invalid record now fails at decode, not at catalog validation. One consequence, named by
  the code review: a CRC-valid `CreateIndex` record with invalid bounds is `WalCorrupted`
  under either `InvalidRecordPolicy`, where `StopBefore` could stop before it when catalog
  validation found it. The engine never wrote such bounds (every DDL path validates before
  the append), so only an engine bug or a corruption that keeps the CRC reaches it. The codec's round-trip
  proptest generates valid bounds; a test feeds each decoder an invalid list.
- **`Column`.** `data` and `validity` become private. Reads: `data()`, `validity()`,
  `into_parts()`. Construction: `Column::new` and `Column::typed` check, always, that both
  parts have the same length and that the variant matches the type. In-place appends go
  through one method in `batch.rs`,
  `fn append_with<R>(&mut self, f: impl FnOnce(&mut ColumnVec, &mut Vec<bool>) -> R) -> R`,
  which checks the two lengths once after `f` (O(1)); decoders call it once per chunk, not per
  value. Before and after the item, the log records the local time of
  `eshop-analytics`' Q2 and Q3 at 1 M lines: a difference above 3 % stops the item.
  **Contract clarification of 2026-11-26:** a median of 5 cannot resolve 3 % on the session
  host (the same binary against itself swings by 15–20 % between sets), so the figure is the
  median paired after/before ratio of 101 interleaved runs, in two sets with a control set of
  the old binary against itself; the item passes if the ratio is at most 1.03 for both
  queries in both sets. Three shapes with an unconditional check in the decoders failed it and
  were not pushed: a closure (`append_with`; Q2 1.035–1.04), a guard whose `Drop` checks (Q2
  1.11–1.16) and a raw accessor with an explicit check on return (Q3 1.036 in one set, inside
  its control's spread but above the rule). **What is implemented:** private fields;
  `new` and `typed` check in every build; readers use `data()`, `validity()`, `into_parts()`;
  the four decoders of `rizzdb-lsm/src/encoding.rs` take `raw_parts_mut()` (two plain `&mut`)
  and call `debug_assert_parts()` on every return path, so their release code is what it was
  and every debug build, hence every test, checks each decoded column; a lint with a fixture
  allows `raw_parts_mut` only in `batch.rs` and `encoding.rs` (1.013–1.025 in both sets).
  `Column::from_parts` is not added: no decoder builds a column from finished parts.

### Line count (criterion 7)

`scripts/count-lines.sh` prints, per crate and in total, lines that are not blank or
comment-only, in three classes fixed by rules and a path list in the script: **test** (files
reachable only through a `mod` under `cfg(test)` or `cfg(loom)`, listed by path; inline test
modules, detected as a column-0 `#[cfg(…test…)]` attribute followed by `mod name {` through
the next column-0 `}`; `tests/` directories), **support** (the files this phase gates behind `testing`, listed by
path at item 1: `rizzdb-log/src/testing.rs`, `testing/full_state.rs`, `state.rs`,
`rizzdb-txn/src/testing.rs`, `columnar.rs`, `lsm/colscan/merge_all.rs`) and **production**
(the rest). The baseline at item 1 uses the same list, so gating a file moves nothing between
classes. The criterion is on the production class; the log reports all three after each item.

## Test plan

| Criterion | Check |
| --- | --- |
| 1 | The table tests; the unchanged torn-tail, corruption and crash tests; the crash campaign after items 2–3; no `FORMAT_[1-5]`, `MANIFEST_V[1-7]`, `PAYLOAD_FORMAT_[2-5]` under `crates/` |
| 2, 3 | The identifiers are gone (`grep`, recorded); every deleted test is listed in the log with the deleted code it tested |
| 4 | The no-feature clippy and both documentation builds pass; the two lint rules |
| 5 | `scripts/check-bench-plain.sh` passes; the bench tests pass |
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
| 1 | `count-lines.sh`; baseline in the log | Criterion 7's script | 80 (shell) / 0 | — | Reviewed | `63c28dd` |
| 2 | `UnsupportedFormat`; manifest formats 1–7, `AnyManifest`, `legacy_database`; ADR-0036, ADR-0018 amendments | Criterion 1 for manifests | −350 / −500 | 1 | Reviewed | `c8cecc5`, `5475b61`, `89b89e2`, `cda40ce` |
| 3 | WAL formats 1–5, payload formats 1–5, test encoders, table tests | Criterion 1 | −400 / −1 200 | 2 | Reviewed | `b58991f`, `6c7b4d3`, `39e297d` |
| 4 | Export vestiges; ADR-0038, ADR-0040 amendments | Criterion 2 | −80 / −100 | — | Reviewed | `1cbb8ea` |
| 5 | `Chunk.shadows`, `Representation`, `Reader` methods, `ApplySink` docs | Criterion 2 | −140 / −60 | — | Reviewed | `9867e73`, `c3d01f8`, `0b35803` |
| 6 | `TableStorage`, `LsmProbe` retired; ADR-0024 amendment | Criterion 3 | −120 / 0 | — | Reviewed | `503c3b3` |
| 7 | `testing` feature in `rizzdb-log` and `rizzdb-lsm` | Criterion 4 for those crates | +40 / 0 | 3 | Reviewed | `ed11e90` |
| 8 | `testing` feature in `rizzdb-txn` and `rizzdb-query`; env switches; the checks and lints | Criterion 4 | +250 / +30 | 6, 7 | Reviewed | `5f13872`, `4774706` |
| 9 | `rizzdb-bench` `verify` feature; `gce-startup.sh`; `crash-campaign.sh` | Criterion 5 | +120 / 0 | 8 | Reviewed | `dd21a4d` |
| 10 | `Bands::from_decoded`; `Column` private fields (about 90 access sites) | Criterion 6 | +150 / +80 | — | Reviewed | `b3699c1`, `49866aa`, `625b9cf` |

Review batches: items 2–3 at `ultra` (an on-disk format trust boundary; run as `max`, row
84); 4–6 at `high`; 7–9 at `high`; 10 with 1 at `high`. Each batch's done gate is one run of
the full checks on the commit that holds the batch and its fixes.

## Cut rules

No item is cut by the coordinator: completing Phase 29's items is P3's exit criterion 3, so
dropping one is a stop-and-ask. If items 7–9 together add more than 800 net production lines,
or an item's diff shows a behaviour change this spec does not name, the coordinator stops the
item and either narrows its design here (a logged contract change) or asks the user.

## Outcome and retro

Closed on 2026-11-26 (decision-log row 97). **Every claim rests on local checks only.**

| Criterion | Verdict | Verified by |
| --- | --- | --- |
| 1 One format check | Met | Table tests at the log layer and through the engine; the `ultra` review's 17 mutations, each caught by a test; crash campaigns after items 2–3, after the review fixes and at the close: 300 of 300 each |
| 2 Vestiges gone | Met | `grep` proofs in the log; review of items 4–6 (no blocking or major finding) |
| 3 Single-implementor traits retired | Met | The same review; ADR-0024 amended |
| 4 No test hook without `testing` | Met | The no-feature clippy and both documentation builds; two lint rules (`cargo tree --target all`; the gate lint); the review of items 7–10 found the feature-off defaults equal to the old ones |
| 5 Benchmarks without test machinery | Met | `check-bench-plain.sh`: 11 commands, `testing: off` |
| 6 Validated constructors | **Met with a confined exception** (row 95) | The four column decoders append through a raw accessor under a lint and check in debug builds only |
| 7 Production line count goes down | **Met, narrowly, on the script's measure** | 57 373 → 57 242 (−131) by `count-lines.sh`; an independent count agrees within 5 lines. The script counts items gated by `cfg(feature = "testing")` inside production files as production: the build without the feature is about 3 200 lines smaller than the baseline |

**Full checks on `3a35b20`** (one run in a separate worktree, `--no-fail-fast`): format, both
clippy runs, the lint script, the whole suite (1 335 of 1 335), doctest, release clippy, loom
(43), both documentation builds, `check-bench-plain.sh`, the column-primary run (1 335 of
1 335), the script lint and a crash campaign (seeds 3000–3049, 300 of 300) passed. The
tiny-LSM run: 1 334 of 1 335, the one failure being row 88's load-sensitive harness test.

**What differed from the design.**

- **Two contract changes from reviews:** a manifest whose format byte is 0 keeps the CRC-first
  rule (the stricter rule would have made a database unopenable after a manifest torn inside
  its first sector); the torn-header area of an invalid segment header is today's rule.
- **Item 5 moved flush timing.** Removing the dead `shadows` bookkeeping dropped a term from
  the memtable's size figure; under tiny settings three crash-loop tests with pinned seeds
  stopped reaching their pinned paths. Proven (restoring the term restores the old outcomes
  exactly; every path stays reachable at the same rate over 501 seeds), the figure made exact
  and the seeds re-pinned once (row 96). Found only because a review happened to run the slow
  tier.
- **Item 10 needed four shapes.** Any unconditional check inside the column decoders measured
  slower than the 3 % rule; the implemented shape leaves their release code as it was (row 95).
- **The `testing` gate reached further than the spec's table:** 30 more test-only items were
  classified by the coordinator after the implementer listed them; three stay because
  production or the measurement build calls them.
- **Deleted against added.** Items 2–6 deleted 717 production lines; gating (items 7–9) and
  the validated constructors added about 590 (accessors, `cfg` helpers, the feature plumbing).

**Retro.**

- **Did CI run?** No. Runs `45904119263` and `45901600383` were refused for billing.
- **Did any required review not happen?** No, with two notes. The `ultra` review of items 2–3
  was the skill at `max`, which made one pass and started no reviewer subagents, plus the
  reviewer's own function-by-function comparison and 17 mutations (row 94). `count-lines.sh`
  (item 1) was missed by the batch of item 10 and reviewed separately at the close: its total
  is right within 5 lines; its robustness findings go to Phase 29b, which adds test files.
- **Estimates against actuals.** Production: estimated about −1 040 net, actual −131 (the
  gating was estimated at +360 and cost about +590; items 2–3 at −750 and delivered −315,
  because the table tests' helpers and the typed error added lines back). Tests: estimated
  −1 700, actual +346. Reviews found: 1 contract-level defect in the design (the byte-0
  manifest), 1 failing check (the documentation build), 2 major script or lint defects, and
  no engine behaviour change.
- **Suggestion box:** see the phase-close report. The ones that cost most in this phase: a
  shared checkout for several agents (a full disk three times, one agent's `git checkout`
  reverting another's notes, a benchmark binary built with foreign changes); slow-tier tests
  with pinned seeds outside the per-push profile; a 3 % performance rule that the session host
  cannot resolve.
- **Process change made already:** implementation of Phase 29b runs one agent at a time in the
  checkout.
