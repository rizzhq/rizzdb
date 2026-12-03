# P3 plan — consolidation

- **Status:** **Closed on 2026-11-30** by the user (row 135; [milestone close](#milestone-close)).
  Approved by the user (2026-11-26, P2 decision log rows 66, 69–71, 73–75): the
  milestone and its three blocks, the exit criteria, delegation, model roles and budget.
  **Started on 2026-11-26** (row 78), under delegation. The items inside Phases 29 and 30 are
  settled in each phase's spec. Every claim rests on local checks only until GitHub Actions
  starts jobs again (row 81).
- **Numbering:** this milestone was inserted after the post-P2 reviews. The former P3 (query
  engine and server) is now [P4](p4-plan.md) with Phases 31–38; replication and partitions are P5.
- **Inputs:** the five independent reviews in `docs/reviews/` (2026-11-25),
  [P2 findings](experiments/p2-findings.md), [P2 decision log](p2-decision-log.md), the user's
  discussion points of 2026-11-26.

## Goal

P2 closed with a storage and transaction core that the reviews rate highly and a set of debts
they agree on independently: the process's independent checks did not run, the crate boundaries
drifted, the engine does not maintain itself, and the headline benchmark ran without maintenance.
P3 adds **no feature and no performance work**. It makes the project cheaper to change and the
engine able to run unattended, so that P4's query engine and server are built on, and measured
against, something that can be operated.

## Principles

- **Delete before refactoring.** Code that guards against users, formats or representations that
  do not exist is removed, not reorganized.
- **Strict where it protects data, pragmatic elsewhere.** Durability, recovery and transaction
  correctness keep their full test net. Performance figures are reported and compared; they gate
  only at milestone close.
- **Behaviour-preserving moves stay small.** A crate move or a split is its own commit with no
  logic change, so the diff reviews as a move.
- **Short specs.** Each phase spec stays under about 600 lines (see Phase 28).

## Exit criteria (accepted by the user, row 74)

1. **Independent gate:** CI runs on every code push within the free Actions minutes, and the full
   matrix runs at least at every phase close; the documents say which gate a claim rests on.
2. **Process matches practice:** `docs/development-process.md` describes the process actually
   used, including delegation and the human checkpoints.
3. **Smaller surface:** the items of Phase 29 are deleted or moved; no test hook is reachable in a
   build without the `testing` feature; the production line count of the workspace goes down.
4. **The engine runs itself:** an engine opened with the default configuration flushes, compacts,
   checkpoints and garbage-collects without the embedder calling anything, and a background
   failure reaches the caller as a typed error.
5. **Review defects closed:** each defect listed in Phase 30a has a test that fails without the fix.
6. **No regression:** the differentials, crash loops and loom tests pass; P2's criteria are
   re-measured once at the close on the P2 host, with maintenance on, and reported beside the P2
   figures (the new figures become P4's baseline input).

**Amendment (2026-11-28, the user's decision, row 116).** The last clause of criterion 3,
"the production line count of the workspace goes down", is no longer a criterion. Asked
whether the miss should be accepted (58 274 lines against the baseline of 57 373, about 700
more after 29c), the user called the count a vanity metric and left the choice to the
coordinator. The rest of criterion 3 stands: the Phase 29 items are deleted or moved, and no
test hook is reachable without the `testing` feature. The count stays in each phase log and
in the milestone close report as information.

## Phases

| # | Phase | Size | Depends on |
| --- | --- | --- | --- |
| 28 | Process and tooling | S | — |
| 29 | Deletion (29a), moves and splits (29b), the foundation and index crates (29c); rows 82, 87, 90 | L | 28 |
| 30a | Review defects | M | 29 |
| 30b | Self-driving engine, benchmark harness and close measurement | M | 30a |

### Phase 28 — process and tooling

Done on 2026-11-26 (rows 67–68): a short CI on code pushes with the full matrix on demand (the
`ci` nextest profile leaves out the 56 tests of 10 s or more: 2 min 3 s against 16 min 24 s for
the full suite on the 4-vCPU development host); the
cloud environment's setup script installs `cargo-nextest` and fetches `refs/`, which gained
RocksDB, arrow-rs, sqlparser-rs, sqllogictest-rs and pgwire.

Done on 2026-11-26 (row 72): the development process rewritten for delegation
([process](../development-process.md), with a table of what P2 taught us): two-tier definition of
done, spec size and phase logs, review rules, cut rules, stop rules and the phase-close report,
model roles, the suggestion box (`docs/suggestions.md`), the ADR lifecycle. The ADR audit is done:
all 40 ADRs checked against the code, 35 with an amendments section, the
[index](../adr/README.md) updated.

Remaining:

- **Top-level documents:** the README states the present (status, the thesis as narrowed by ADR
  0035, the real workspace); RFC 0001 gets a "historical" banner.
- **Raw experiment output** stops going into git (8.8 MB, 1 127 files in P2); the bench bucket
  keeps it and the repository keeps the results document and a run manifest.
- **Standing comparison table** (reported, not gated): the long-term goal is parity with
  PostgreSQL on OLTP, SQLite on embedded use and DuckDB on analytics. The spec defines one small
  workload per comparison on the P2 host, including DuckDB at its default thread count and a
  current DuckDB release; every later phase with a measurement reports the table.
- **Check commands:** the loom filter and warnings, the empty doctest run
  ([suggestions](../suggestions.md)).
- **First hosted CI run** after 2026-12-01, with the fast job's duration recorded.

**Closed on 2026-11-26** (row 89; [spec](phases/phase-28-process-and-tooling.md),
[log](phases/logs/phase-28-log.md)) with everything above done except the first hosted runs,
which stay open until Actions starts jobs (row 81). Local checks only. Added beyond the list:
a script lint with its workflow, a slot-rule and a loom-name fixture, and a lint check that a
missing fixture fails. One load-sensitive harness test failed under load in the tiny-LSM run
and is placed in Phase 30a (row 88).

### Phase 29 — deletion and crate boundaries

- **Format archaeology:** one fixed header check (`UnsupportedFormat { found, expected }`)
  replaces the recognition code and test encoders for manifest versions 1–7, WAL formats 1–5 and
  record versions 1–5.
- **Vestiges:** `ExportMode`, `Exported::Linked` and `Vfs::local_dir` (hard-link export, cut);
  `Chunk.shadows` and its bookkeeping on every push (projections, retired); `AnyManifest`;
  `SyncWriter::as_any_mut`; the unused `Reader` methods; `DurableState`.
- **Single-implementor traits:** `TableStorage` and `LsmProbe` have one implementation; keep the
  traits that give a real seam and retire the rest (ADR 0024 amended).
- **Crates:** `rizzdb-column` folds into `rizzdb-lsm`; the column scan (no transaction dependency)
  moves to `rizzdb-lsm`; indexes and facets leave `rizzdb-txn` as `rizzdb-index`;
  `rizzdb_core::query` moves to `rizzdb-query`.
- **`EngineInner`:** its 48 fields are grouped into owned subsystem structs; `index.rs`, `lsm.rs`
  and `run.rs` are split by ownership, not by length.
- **Test machinery:** `TestHooks`, the `testing` modules, the merge-all oracle and the hot-path
  thread-local counters move behind a `testing` cargo feature.
- **Facade:** the embedding crate (`rizzdb`) that hides the internals is built with P4's server,
  not here (row 71).

**29a (deletion) closed on 2026-11-26** (row 97; [spec](phases/phase-29a-deletion.md),
[log](phases/logs/phase-29a-log.md)): one format check with a typed error; the export,
shadow, `Representation` and `Reader` vestiges and the two single-implementor traits gone;
test machinery behind a `testing` feature and benchmarks built without it; validated
constructors. Local checks only. **29b (moves and splits) closed on 2026-11-27** (row 106;
[spec](phases/phase-29b-crate-boundaries.md), [log](phases/logs/phase-29b-log.md)):
`rizzdb-column` folded into `rizzdb-lsm`, the column scan in `rizzdb-lsm`, the query AST in
`rizzdb-query`, four files split, the probe lint replaced by visibility; every move checked by
`check-move.py` and `check-mir.sh`. Production lines 57 913 (+540 against the P3 baseline).
Local checks only. **29c** (the foundation and index crates,
[spec](phases/phase-29c-index-crate.md), ADR 0041) follows; its expected total is about
58 620, above the baseline; the user answered on 2026-11-28 (row 116, amendment below), so
item 1 starts.

**30a: items 1–11 and 13–26 closed on 2026-11-28** (row 112;
[spec](phases/phase-30a-review-defects.md), [log](phases/logs/phase-30a-log.md)); item 12 (the
attach mutation cap) follows 29c, so the phase is open. Production lines 58 274. Local checks
only.

Phase 30 is split in two (row 77): the defects are small, independent fixes that each come with
a failing test; the maintenance driver is one design with an ADR. Separating them keeps both
specs short and lets the defects close first.

### Phase 30a — review defects

Each item is a failing test first, then the fix. The full list is in the
[triage](review-triage.md) (rows placed in 30a).

- **First:** the `ultra` review of `0766432` (the FOR code-domain filter, a format trust
  boundary) that P2 required and never ran.
- **Data safety:** `Engine::create` deletes foreign files in a non-empty directory that is not a
  database; backup cleanup can leave a manifest that refers to deleted files; no parent-directory
  fsync after creating the database directory; the torn-tail rule rests on an unasserted caller
  convention.
- **Wrong results:** a retained `Plan` reads the wrong column after drop and re-add of a column.
- **Bounds and races:** the index-attach work bound is bypassed by one large commit; the
  conflict-table prune budget ignores unique-index tuples; `SpareMaker` underflow; the
  `checkpoint_wal_mark` race.
- **Panics:** `DataType::Decimal` with a precision above 18; `IndexDef::bitmap_positions` on an
  ordered index.
- **Oracles and checks:** the model's `insert_as` skips the unique check; the differentials run
  once in `release`; a debug-mode recheck on ordered-index reads; cross-layer cases for float
  equality; the wall-clock-coupled `workload_matches_the_shadow_oracle` and the load-sensitive
  `eshop_paced_analytics_skips_above_its_capacity`, `filtered_counts_over_an_index_built_online`
  and `a_failing_help_flush_is_retried_only_after_its_backoff` (rows 88, 94, 96).
- **Planner:** two-sided range pushdown on column scans drops the second bound.

### Phase 30b — self-driving engine, benchmark harness and close measurement

- **Maintenance driver:** the engine owns GC, flush, compaction and checkpoint scheduling; the
  default configuration has an executor; one shared worker pool woken by work replaces one thread
  per task polling every millisecond. ADR 0011's seeded deterministic executor is built here or
  that decision is superseded ([suggestions](../suggestions.md)).
- **Errors and logging:** background errors are surfaced, not mapped to idle; structured logging.
- **Settle points and close** (moved from the former engine-bounds phase, row 69; P2 row 43(e)):
  `maintain_storage` tells idle from busy (`CompactStep::Busy`), close does not abandon a
  multi-step compaction, the bench's settle fix (`1422cae`) moves into the engine, and
  `Engine::close` is fallible. `wait_until_covered` waits instead of spinning.
- **Benchmark harness:** the e-shop runs with the executor, WAL preallocation and GC on, for long
  enough to reach a steady state, with seeds varied across runs and the analytics cross-check
  comparing full results automatically; the gateway's and the startup script's defects (shared
  session, timeouts, token in arguments, swallowed failures, unpinned image).
- **Close measurement** (criterion 6), reporting p99.9, Q1, DuckDB at its default thread count
  and a current DuckDB beside the P2 figures.

## Verification tooling

Not adopted in P3: Quint, TLA+ or Lean. The model, loom and `SimVfs` cover the single-node
protocols, and the gaps the reviews name are testing gaps (a black-box checker over concurrent
histories, crashes during group commit with several writers, decoder fuzzing). Those are P4
items before the server. A specification language is reconsidered for replication (P5), where
the protocol is new and distributed.

## Review findings

Every finding of the five post-P2 reviews is placed in [review-triage.md](review-triage.md)
(accepted, row 77). Its rows for Phases 28–30b extend the lists above.

## Budget

The close measurement is one launch under the limits decided for P4 (≤ ≈ $5 per launch, within
P4's ≤ ≈ $15 total; rows 65, 75).

## Milestone close

**Closed on 2026-11-30** (the user's decision, row 135). The full matrix ran on GitHub Actions
for the first time, on `ac7c74a`: run 46496597385: `full`, `lsm-tiny`, `differentials` and `storage-column` green, 24 min.

| Criterion | Verdict |
| --- | --- |
| 1 Independent gate | Met. The short CI runs on code pushes (first hosted success on `2e3745b`, 2026-11-30); the full matrix is started by hand and passed on `ac7c74a`. Until 2026-11-30 every phase close rested on local checks only, and each phase's documents say so. |
| 2 Process matches practice | Met: [development-process.md](../development-process.md), rewritten twice during P3 (rows 72, 128, 129) to the process in use. |
| 3 Smaller surface | Met as amended (row 116): the Phase 29 items are deleted or moved; test hooks are behind the `testing` feature. |
| 4 The engine runs itself | Met ([Phase 30b outcome](phases/phase-30b-self-driving-engine.md#outcome-and-retro); ADR 0042). |
| 5 Review defects closed | Met: 30a items 1–26, each fix with a test ([spec](phases/phase-30a-review-defects.md#outcome-and-retro)). |
| 6 No regression | Met: differentials, crash campaign (seeds 3900–3949, 300 of 300) and loom pass; P2's criteria were re-measured once with maintenance on (`p3-close-1`, [results](experiments/phase-30b-results.md)), every P2 gate met. |

**Accepted by the user at the close:** the figures worse than P2's with no gate missed
([results, "Regressions against P2"](experiments/phase-30b-results.md#regressions-against-p2)),
among them the half-load checkout p99 (4.789 ms against 4.514 ms) and the equal-work ratio at
100 commits/s (4.451 against 4.159, one seed). They are reported, not tuned.

**Carried to the [roadmap](../roadmap.md):** the standing comparison table has no figures (its
driver was not built; section 6); the current-DuckDB column and `SeededExecutor`'s wider use
were cut (row 128); the engine-bounds and verification items of the review triage (section 5).

**Production lines** (information only, row 116; `scripts/count-lines.sh`): 60 831 against the
P3 baseline of 57 373. The growth is Phase 30b's maintenance driver and Phase 29c's crates.
