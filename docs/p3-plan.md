# P3 plan — consolidation

- **Status:** Draft (2026-11-26). The milestone and its three blocks are decided by the user (P2
  decision log row 66); the items inside each block are **proposals** until the phase's spec is
  approved.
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

## Exit criteria (proposals)

1. **Independent gate:** CI runs on every code push within the free Actions minutes, and the full
   matrix runs at least at every phase close; the documents say which gate a claim rests on.
2. **Process matches practice:** `docs/development-process.md` describes the process actually
   used, including delegation and the human checkpoints.
3. **Smaller surface:** the items of Phase 29 are deleted or moved; no test hook is reachable in a
   build without the `testing` feature; the production line count of the workspace goes down.
4. **The engine runs itself:** an engine opened with the default configuration flushes, compacts,
   checkpoints and garbage-collects without the embedder calling anything, and a background
   failure reaches the caller as a typed error.
5. **Review defects closed:** each defect listed in Phase 30 has a test that fails without the fix.
6. **No regression:** the differentials, crash loops and loom tests pass; P2's criteria are
   re-measured once at the close on the P2 host, with maintenance on, and reported beside the P2
   figures (the new figures become P4's baseline input).

## Phases

| # | Phase | Size | Depends on |
| --- | --- | --- | --- |
| 28 | Process and tooling | S | — |
| 29 | Deletion and crate boundaries | M | 28 |
| 30 | Self-driving engine and review defects | M | 29 |

### Phase 28 — process and tooling

Done on 2026-11-26 (rows 67–68): a short CI on code pushes with the full matrix on demand (the
`ci` nextest profile leaves out the 56 tests of 10 s or more: 2 min 3 s against 16 min 24 s for
the full suite on the 4-vCPU development host); the
cloud environment's setup script installs `cargo-nextest` and fetches `refs/`, which gained
RocksDB, arrow-rs, sqlparser-rs, sqllogictest-rs and pgwire.

Proposed:

- **Two-tier definition of done.** Per push: format, clippy, the lint script and the fast test
  profile. Per work-item or phase close: the full matrix (default, tiny LSM, column-primary, loom,
  docs). `AGENTS.md` and the process document list both, and include the `NEXDB_STORAGE=column`
  run that CI has and `AGENTS.md` lacks.
- **Spec size.** A spec holds the design contract (interfaces, formats, invariants, failure
  matrix, gates, work items) in about 600 lines; implementation notes go to a separate log file.
  At most two agent review rounds; a third means the phase is split.
- **Cut rules** count production lines only, never tests, and a cut that changes an accepted ADR
  amends that ADR in the same commit.
- **Human checkpoints an agent cannot waive:** ADR acceptance, the wording of exit criteria, and
  phase close. Everything else may be delegated; the process document says so.
- **Model roles:** specs and spec reviews by the strongest available model, implementation by a
  cheaper one, code review by a model other than the author's.
- **Agent suggestion box:** `docs/suggestions.md`, where an agent appends friction and
  improvement ideas about the process, the tooling and the codebase as it works (one dated line
  each); the user triages it at each phase close, and the retro cites it.
- **ADR hygiene:** a dated "Amended by" or "Superseded in part by" line at the top of every ADR
  whose body no longer matches the code (0008, 0009, 0032, 0034, 0038, 0039 at least).
- **Top-level documents:** the README states the present (status, the thesis as narrowed by ADR
  0035, the real workspace); RFC 0001 gets a "historical" banner.
- **Raw experiment output** stops going into git (8.8 MB, 1 127 files in P2); the bench bucket
  keeps it and the repository keeps the results document and a run manifest.
- **Standing comparison table** (reported, not gated): the long-term goal is parity with
  PostgreSQL on OLTP, SQLite on embedded use and DuckDB on analytics. The spec defines one small
  workload per comparison on the P2 host, including DuckDB at its default thread count and a
  current DuckDB release; every later phase with a measurement reports the table.

### Phase 29 — deletion and crate boundaries

- **Format archaeology:** one fixed header check (`UnsupportedFormat { found, expected }`)
  replaces the recognition code and test encoders for manifest versions 1–7, WAL formats 1–5 and
  record versions 1–5.
- **Vestiges:** `ExportMode`, `Exported::Linked` and `Vfs::local_dir` (hard-link export, cut);
  `Chunk.shadows` and its bookkeeping on every push (projections, retired); `AnyManifest`;
  `SyncWriter::as_any_mut`; the unused `Reader` methods; `DurableState`.
- **Single-implementor traits:** `TableStorage` and `LsmProbe` have one implementation; keep the
  traits that give a real seam and retire the rest (ADR 0024 amended).
- **Crates:** `nexdb-column` folds into `nexdb-lsm`; the column scan (no transaction dependency)
  moves to `nexdb-lsm`; indexes and facets leave `nexdb-txn` as `nexdb-index`;
  `nexdb_core::query` moves to `nexdb-query`.
- **`EngineInner`:** its 48 fields are grouped into owned subsystem structs; `index.rs`, `lsm.rs`
  and `run.rs` are split by ownership, not by length.
- **Test machinery:** `TestHooks`, the `testing` modules, the merge-all oracle and the hot-path
  thread-local counters move behind a `testing` cargo feature.
- **Facade:** whether an embedding crate (`nexdb`) that hides the internals belongs here or with
  P4's server is an [open question](#open-questions).

### Phase 30 — self-driving engine and review defects

- **Maintenance driver:** the engine owns GC, flush, compaction and checkpoint scheduling; the
  default configuration has an executor; one shared worker pool woken by work replaces one thread
  per task polling every millisecond.
- **Errors and logging:** background errors are surfaced, not mapped to idle; structured logging;
  a fallible `Engine::close`.
- **Defects from the reviews:**
  - `Engine::create` deletes foreign files in a non-empty directory that is not a database;
  - a retained `Plan` reads the wrong column after drop and re-add of a column;
  - backup cleanup can leave a manifest that refers to deleted files;
  - the index-attach work bound is bypassed by one large commit;
  - the conflict-table prune budget ignores unique-index tuples;
  - `SpareMaker` underflow and the `checkpoint_wal_mark` race;
  - `DataType::Decimal` with a precision above 18 panics;
  - no parent-directory fsync after creating the database directory;
  - two-sided range pushdown on column scans drops the second bound.
- **Benchmark harness:** the e-shop runs with the executor, WAL preallocation and GC on, for long
  enough to reach a steady state, with seeds varied across runs and the analytics cross-check
  comparing full results automatically.
- **Close measurement** (criterion 6).

## Verification tooling

Not adopted in P3: Quint, TLA+ or Lean. The model, loom and `SimVfs` cover the single-node
protocols, and the gaps the reviews name are testing gaps (a black-box checker over concurrent
histories, crashes during group commit with several writers, decoder fuzzing). Those are P4
items before the server. A specification language is reconsidered for replication (P5), where
the protocol is new and distributed.

## Open questions

1. **Old Phase 29** (now P4 Phase 32, engine bounds and settle points): do its settle points and
   close items move into Phase 30 here, since they are part of an engine that runs itself?
   Proposal: yes for settle points and close; the fd bound, the catch-up bound and the WAL tail
   trim stay in P4.
2. **Facade crate:** here or in P4?
3. **Delegation:** is P3 delegated as P2 was, with the human checkpoints of Phase 28?
4. **Budget:** the close measurement is one launch of about the cost of a P2 run; under P4's
   decided limits (row 65) or its own?
