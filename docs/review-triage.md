# Triage of the post-P2 review findings

- **Status:** Accepted by the user (2026-11-26, P2 decision log row 77). A finding moves to
  another place only by a decision-log row.
- **Purpose:** every finding of the five reviews in `docs/reviews/` (2026-11-25) gets one place:
  a phase of [P3](p3-plan.md) or [P4](p4-plan.md), P5, done, or not planned with a reason. A
  finding that is not here was merged into a row that covers it.
- **Sources:** F = `project/fable`, C = `project/carbon`, As = `project/astra`,
  Ag = `project/antigravity`, Ag2 = `p2/antigravity`.
- **Rule used:** P3 takes what protects data, what lets the engine run unattended, and deletions.
  Performance and anything in code that P4 rewrites (planner, executor) goes to P4.

Counts (109 rows, by first place named): P3 Phase 28: 10, Phase 29: 14, Phase 30a: 19,
Phase 30b: 14; P4: 35; P5: 2; done: 9; not planned: 6.

## Defects that can lose data, return a wrong result or panic

| Finding | Source | Place |
| --- | --- | --- |
| `Engine::create` deletes every file in a non-empty directory that is not a database | F | P3 / 30a |
| A retained `Plan` reads the wrong column after a column is dropped and re-added (reproduced) | As | P3 / 30a |
| Failed backup cleanup can leave a manifest that refers to deleted files | As | P3 / 30a |
| Index attach: one large commit bypasses the `4 × N` work bound inside the commit section | As | P3 / 30a |
| Conflict-table prune budget ignores unique-index tuples; the table grows without bound | F, Ag | P3 / 30a |
| `SpareMaker::make` underflow disables WAL preallocation for good | Ag | P3 / 30a |
| `checkpoint_step` can move `checkpoint_wal_mark` backwards | Ag | P3 / 30a |
| `DataType::Decimal` with precision above 18 panics; public fields bypass the constructor | Ag | P3 / 30a |
| `IndexDef::bitmap_positions` panics on an ordered index | Ag | P3 / 30a |
| No parent-directory fsync after creating the database directory | F | P3 / 30a |
| Torn-tail safety rests on a caller convention; assert it | F | P3 / 30a |
| The model's `insert_as` skips the unique check, so the oracle is weaker than the engine | Ag | P3 / 30a |
| The no-merge scan's cross-checks are debug-only; run the differentials once in `release` | F | P3 / 30a |
| Ordered-index reads never recheck the tuple; add a debug-mode recheck | F | P3 / 30a |
| The required `ultra` review of `0766432` (FOR code-domain filter, a format trust boundary) never ran | Ag, Ag2 | P3 / 30a, first item |
| The planner's comment on float equality and signed zero disagrees with `Value`; add cross-layer cases | As | P3 / 30a |
| Two-sided range pushdown on column scans drops the second bound (slow, not wrong) | C | P3 / 30a |
| 64 MiB manifest cap: once the snapshot passes it, every roll fails | F | P4 / 32 |
| A failed ordered-index build is not durable; a reopen restarts the same build | F | P4 / 32 |
| Bitmap value codes are never freed; the only cap is a test hook and reaching it panics in commit apply | F | P4 / 32 |
| A row group has no byte bound within one sequence | F | P4 / 32 |
| Expression recursion is uncapped | F | P4 / 36 |

## The engine running unattended

| Finding | Source | Place |
| --- | --- | --- |
| Nothing in the engine calls `gc()` | F | P3 / 30b |
| `EngineConfig::default()` has no executor: no flush, compaction, checkpoint or preallocation | C, Ag | P3 / 30b |
| The storage task maps every error to idle; there is no logging | F | P3 / 30b |
| One OS thread per task polling every millisecond; stopped tasks are never pruned | F, Ag, As | P3 / 30b |
| No fallible `Engine::close`; `Drop` discards the seal error and abandons a multi-step compaction | Ag, C, As | P3 / 30b |
| `maintain_storage` cannot tell idle from busy | As, C | P3 / 30b |
| `wait_until_covered` spins on `yield_now` | Ag2 | P3 / 30b |
| One open fd per run, no cap | all | P4 / 32 |
| Index-attach catch-up is bounded in rounds, not work or time | C | P4 / 32 |
| Stalls return `WriteStalled` after 60 s; no slowdown stage, no priority for the stalled tree | F | P4 / 32 |
| Conflict table, index roots and key-log memtables are outside `memory_budget` | C | P4 / 32 |
| WAL replay and directory probes read whole segments into memory | C | P4 / 32 |
| Each backup exports a full preallocated WAL segment | C, As | P4 / 32 |
| A long snapshot holds the single GC watermark, and the bitmap dirty set grows under it | F | P4 / 31 (measured), then a design question |
| A parked `OwnedTxn` holds both horizons; a leaked `Session` keeps the directory lock with no diagnostic | F | P4 / 37 |
| `Session::read_at` and `Session::sync` | C, Ag | P4 / 37 |
| Metrics and a single observability surface | Ag | P4 / 37 (logging is P3 / 30b) |
| Hard-link export | C | P5 (P2 row 63) |

## Structure and deletion

| Finding | Source | Place |
| --- | --- | --- |
| Recognition code and test encoders for dead manifest, WAL and record formats | C, Ag, F | P3 / 29 |
| Vestiges of the cut hard-link export: `ExportMode`, `Exported::Linked`, `Vfs::local_dir` | C, Ag2, F | P3 / 29 |
| Dead projection code that still runs on every `DeltaWriter::push` (`Chunk.shadows`) | Ag | P3 / 29 |
| `AnyManifest`, `SyncWriter::as_any_mut`, overlapping `ApplySink` methods, unused `Reader` methods, `DurableState` | Ag, C, F | P3 / 29 (the `ApplySink` pairs are two states, documented, not merged: row 85) |
| Single-implementor traits (`TableStorage`, `LsmProbe`) | F, Ag | P3 / 29 |
| `rizzdb-column` holds only a memtable; fold it into `rizzdb-lsm` | all | P3 / 29 |
| The column scan has no transaction dependency; move it to `rizzdb-lsm` | Ag | P3 / 29 |
| Indexes and facets inside `rizzdb-txn`; extract `rizzdb-index` | Ag, F, As | P3 / 29 |
| `rizzdb_core::query` belongs in `rizzdb-query` | C, Ag | P3 / 29 |
| `EngineInner` has 48 fields across 15 `impl` blocks | all | P3 / 29 |
| `index.rs`, `lsm.rs`, `run.rs`, `manifest.rs` are monoliths; split by ownership | C, Ag, As | P3 / 29 |
| Test hooks, `testing` modules, the merge-all oracle and hot-path counters are in production builds | F, Ag, As, C | P3 / 29 |
| `Bands::decoded` and `Column`'s fields are public without validation | Ag2 | P3 / 29 |
| The awk lints are textual; the slot rule has no fixture | F, Ag, As | P3 / 28 (fixture); P3 / 29 (replace by visibility where a boundary moves) |
| `rizzdb-bench`: 19 hand-parsed subcommands mixing verification harnesses and benchmarks | Ag | P3 / 29 (split harnesses from benchmarks only) |
| `tests/model/src/history.rs`: 17 flags, 38 table-specific operations | Ag | P4 / 33, before joins |
| No facade crate; `Engine: Deref<Target = EngineInner>`; storage chosen in `EngineConfig`, not the table definition; positional rows | Ag | P4 / 37 (P2 row 71) |
| `Reader` mirrors `Txn` with concrete `rizzdb-txn` types | Ag | P4 / 33 |
| No `DROP TABLE`, truncate or rename | F, Ag | P4 / 36 |
| Sync, thread-local engine against an async server; `BatchStream` borrows the transaction | Ag | P4 / 37 |
| Dense timestamps, one commit section, no partition id, no replication position in the log | Ag | P5 |
| Closed `IndexKind`; no extension framework for JSON, full-text or vector indexes | Ag | Not planned: beyond P5; no workload asks for it yet |
| `StdVfs` is Unix-only | Ag | Not planned: no Windows target |
| Savepoints | Ag | Not planned until a SQL statement needs them |

## Performance (none of it in P3)

| Finding | Source | Place |
| --- | --- | --- |
| The benchmark behind criteria 1 and 3 ran without executor, GC or checkpoints; the checkout tail is inline flushes | F, C, Ag | P3 / 30b (harness and close measurement) |
| The planner's rule cascade, tuned constants, unstripped residuals, kernel fallback cliff, double sort, no top-K, one result batch | F, C, As | P4 / 33 |
| `Vec<bool>` validity and `Vec<Option<bool>>` intermediates | C, F | P4 / 33 |
| Descending ordered scan reads the whole prefix to serve a limit | As | P4 / 34 |
| Row build cost: `Vec<Value>` with an allocation per text value; composite keys cannot use the point path | C | P4 / 34 |
| Hot-path allocations: `BlockCache::shard`, NULL pushes, column-scan merge loop, eager encoding candidates, linear `find_min`, linear catalog lookups, two lock round trips for async commits | Ag, F | P4 / 34, after the baseline shows which matter |
| Column-primary tables pay about 43 B per row for the key tree; no prefix or block compression | C | P4 / 31 (measured), then a design question with P5's partitions |
| The single commit section: W1 → W2 does not scale; name the limit and measure the cost per index | F | P4 / 31 |
| Parallel operators; `sqlparser`; Arrow at the boundary | F, C | P4 open questions 5–7 |
| Row-primary against column-primary on the same workload | F | P4 / 31 |

## Tests, tooling and the benchmark harness

| Finding | Source | Place |
| --- | --- | --- |
| The loom filter matches `bloom`; the loom build has 14 warnings | C | P3 / 28 |
| The doctest command runs no doctest | F, As | P3 / 28 |
| The release build has warnings that debug clippy does not see | F | P3 / 28 |
| A compiled Python cache file is committed | F | P3 / 28 |
| The 300-run crash campaign is manual and its output is not archived | F, Ag | P3 / 28 (a hand-started job that archives) |
| No CI for the gateway and startup scripts | Ag | P3 / 28 (lint only) |
| `workload_matches_the_shadow_oracle` depends on wall-clock time and failed on a reviewer's host | C | P3 / 30a |
| `eshop_paced_analytics_skips_above_its_capacity` is load-sensitive: it failed in Phase 28's tiny-LSM full run under load (added 2026-11-26, row 88) | Phase 28 close | P3 / 30a |
| `facets filtered_counts_over_an_index_built_online` is load-sensitive: it failed once in a fast-profile run under load and passed 9 of 9 alone (added 2026-11-26, row 94) | Phase 29a | P3 / 30a |
| `a_failing_help_flush_is_retried_only_after_its_backoff` is load-sensitive: it failed under a host load of 13 and passed 40 of 40 alone before and after P3's changes (added 2026-11-26, row 96) | Phase 29a | P3 / 30a |
| `FaultyTable`'s `ApplySink` impl may not forward the ordered-index methods, so read-fault tests over ordered indexes would test less than they claim (reported by a review pass in Phase 29b, unverified; added 2026-11-26, row 98) | Phase 29b | P3 / 30a (verify first) |
| The column scans break a tie on an equal `(sequence, ts)` by source order, the docs require memtables "newest first", and no test fails when the frozen memtables are reversed. To verify: can two sources of one root hold one `(sequence, ts)` with different contents (a frozen memtable beside its uninstalled run holds equal ones)? If so, a test pins the order; if not, the docs say why the order cannot matter (found by the review of Phase 29b item 8; added 2026-11-27) | Phase 29b | P3 / 30a (verify first) |
| Gateway: a session shared across threads, no HTTP timeouts, token in `git clone` arguments, unpinned image | Ag | P3 / 30b |
| Startup script: failures of the DuckDB side, `fio` and upload are swallowed; DuckDB download unverified | Ag | P3 / 30b |
| The analytics cross-check compares three scalars by eye; "cold" Q2 and Q3 share Q1's cache | As, F, Ag2 | P3 / 30b |
| The three runs share one seed; gate p99.9; report Q1, DuckDB at default threads and a current DuckDB | F | P3 / 30b (close measurement) |
| Criterion 6's equal-work run is too short for a checkpoint to fire | C | P3 / 30b (close measurement) |
| Pinned crash-loop seeds need re-pinning after engine changes | F | P4 / 32 |
| No multi-writer crash loop; no black-box checker over concurrent histories | F | P4 / 32 |
| No fuzzing of the WAL, manifest and run decoders; no Miri or sanitizer job | F | P4 / 32 |
| Loom gaps: backup against cleanup and close, block cache, the real build job, registry races | Ag | P4 / 32 |
| `SimVfs` does not model bit rot on synced data, persistent ENOSPC or errors on create, rename and read | F | P4 / 32 |
| No external SQL differential | C, As | P4 / 33 |
| Checkout outcomes are not reported by type; larger-than-memory headroom of 0.055 % sampled once a second | As | P4 / 31 |
| Tiny LSM and column-primary are never run together | Ag | Not planned: a fourth full run for a combination with no known failure |
| No coverage report, no benchmark regression tracking | F | Not planned for P3 or P4; the standing comparison table covers regressions |

## Documents and process

| Finding | Source | Place |
| --- | --- | --- |
| The README describes a project that does not exist; RFC 0001 has no historical banner | all | P3 / 28 |
| `Engine::open` documents a broader refusal than it implements; the query crate's example is ignored | As | P3 / 28 |
| 8.8 MB of raw benchmark output in git | Ag, Ag2 | P3 / 28 |
| ADR bodies contradict the code | all | Done (P2 row 72) |
| CI ran no job in P2; rebuilds on documentation pushes; `AGENTS.md` lacks the column run | F, Ag, C | Done (rows 67, 72) |
| The human gate was replaced without updating the process | F | Done (rows 70, 72) |
| Specs of 2 400–4 000 lines; three and four review rounds | all | Done (row 72) |
| Cut rules count test lines | C, Ag2 | Done (row 72) |
| A required review was skipped silently; `Reviewed` status unused | Ag2 | Done (row 72) |
| The 50-run rule | C, Ag2 | Done (row 54) |
| Exit criteria narrowed under delegation | Ag2, F | Done (row 72, stop rules) |
| P3 was ten phases | all | Done (rows 63, 66) |
| Trunk-only without a pre-merge check | C | Not planned: mainline development is the user's decision; batch reviews and CI are the check |
